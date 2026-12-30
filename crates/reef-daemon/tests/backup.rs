//! Local backup and restore end to end (R1.18, ADR 0020): a backup taken
//! while agents write restores to a daemon that serves the same changes and
//! operation log, with no workspace lost and no lease reclaimed on the
//! first tick; quiesce and resume; the refusal rules; colocated
//! repositories; restoring to a new root; and GC's retention floor.
//! Numbered as the brief numbers them. The brief's test configuration:
//! `lease.default = 30s`, `restart_grace = 5s`, `tick = 500ms`,
//! `watcher.debounce = 100ms`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use common::{GIT_ONLY, SyntheticRepo, TestBackend, TestDaemon, logs, test_settings};
use jj_lib::backend::CommitId;
use jj_lib::repo::Repo as _;
use reef_api::v1::{
    BackupResponse, BackupStep, CreateWorkspaceRequest, IfNotJj, ListWorkspacesRequest, Workspace,
    WorkspaceState, create_workspace_request,
};
use reef_daemon::client::json::millis_of;
use reef_daemon::config::Config;
use reef_daemon::db::META_REMATERIALIZE_PENDING;
use reef_daemon::maintenance::backup::{HEADS_FILE, MANIFEST_FILE, Manifest, read_op_heads};
use reef_daemon::maintenance::restore::{RestoreError, RestoreOptions, RestoreReport, restore};
use reef_daemon::model::{RepoId, Timestamp};
use reef_daemon::testing::unmount_under;
use reef_lib::error::{Classify as _, ErrorKind};
use reef_lib::jj::{CommitIdHex, Repo, RepoPath, index_dir, op_store_dir};
use reef_testing::synth::Preset;

const OWNER: &str = "tester@host";

/// The brief's settings, plus whatever `configure` changes.
async fn fixture_with_on(
    backend: TestBackend,
    configure: impl FnOnce(&mut Config),
) -> (TestDaemon, SyntheticRepo) {
    logs();
    TestDaemon::with_synthetic_repo_and_on(backend, Preset::Small, |config| {
        brief_config(config);
        configure(config);
    })
    .await
}

fn brief_config(config: &mut Config) {
    config.file.lease.default = Duration::from_secs(30);
    config.file.lease.restart_grace = Duration::from_secs(5);
    config.file.lease.tick = Duration::from_millis(500);
    config.file.watcher.debounce = Duration::from_millis(100);
}

/// [`fixture_with_on`] with explicit snapshots only, so each test knows its
/// commits.
async fn fixture_on(backend: TestBackend) -> (TestDaemon, SyntheticRepo) {
    let (daemon, repo) = fixture_with_on(backend, |_| {}).await;
    daemon.handle.state().manager.scheduler().pause_watcher();
    (daemon, repo)
}

async fn create(
    daemon: &TestDaemon,
    repo: &str,
    start: Option<create_workspace_request::Start>,
) -> Workspace {
    daemon
        .client
        .create_workspace(CreateWorkspaceRequest {
            repo: repo.to_owned(),
            start,
            owner: OWNER.to_owned(),
            ..CreateWorkspaceRequest::default()
        })
        .await
        .unwrap()
        .workspace
        .unwrap()
}

fn write(ws: &Workspace, path: &str, contents: &str) {
    std::fs::write(Path::new(&ws.path).join(path), contents).unwrap();
}

/// An explicit snapshot; returns the workspace's commit and the operation.
async fn snapshot(daemon: &TestDaemon, repo: &str, ws: &Workspace) -> (String, String) {
    let response = daemon
        .client
        .snapshot_workspace(repo, &ws.id, "")
        .await
        .unwrap();
    let operation = response.operation.map(|op| op.id).unwrap_or_default();
    (response.commit_id, operation)
}

async fn workspaces(daemon: &TestDaemon, repo: &str) -> Vec<Workspace> {
    daemon
        .client
        .list_workspaces(ListWorkspacesRequest {
            repo: repo.to_owned(),
            ..ListWorkspacesRequest::default()
        })
        .await
        .unwrap()
}

/// A backup of `repo` (empty for every repository) into `dest`: its
/// progress messages and its manifest.
async fn backup(daemon: &TestDaemon, dest: &Path, repo: &str) -> (Vec<BackupResponse>, Manifest) {
    let mut stream = daemon.client.backup(dest, repo).await.unwrap();
    let mut steps = Vec::new();
    while let Some(step) = stream.message().await.unwrap() {
        steps.push(step);
    }
    let last = steps.last().expect("a last message");
    assert_eq!(last.step(), BackupStep::Done, "{steps:?}");
    assert_eq!(Path::new(&last.manifest_path), dest.join(MANIFEST_FILE));
    (steps, Manifest::read(dest).unwrap())
}

/// Restore options for a state directory, from `config`'s lease settings.
fn options(config: &Config, into: &Path) -> RestoreOptions {
    RestoreOptions {
        into: into.to_owned(),
        repo: None,
        root: None,
        force: false,
        lease: config.file.lease.clone(),
        settings: test_settings(),
    }
}

async fn run_restore(src: &Path, opts: RestoreOptions) -> Result<RestoreReport, RestoreError> {
    let src = src.to_owned();
    tokio::task::spawn_blocking(move || restore(&src, &opts))
        .await
        .unwrap()
}

/// The repository at `root`, opened fresh at head, off the runtime.
async fn open(root: &Path) -> Repo {
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || {
        pollster::block_on(Repo::open(&root, &test_settings())).unwrap()
    })
    .await
    .unwrap()
}

/// `path` in `commit`'s tree, as text.
async fn file_at(root: &Path, commit: &str, path: &str) -> Option<String> {
    let repo = open(root).await;
    let (commit, path) = (commit.parse::<CommitIdHex>().unwrap(), path.to_owned());
    tokio::task::spawn_blocking(move || {
        let path = RepoPath::from_internal_string(&path).unwrap();
        pollster::block_on(repo.read_file_at(&commit, path))
            .unwrap()
            .map(|bytes| String::from_utf8(bytes).unwrap())
    })
    .await
    .unwrap()
}

async fn has_commit(root: &Path, commit: &str) -> bool {
    let repo = open(root).await;
    let id = CommitId::try_from_hex(commit).unwrap();
    repo.head().store().get_commit(&id).is_ok()
}

/// The operation ids of the whole log at `root`'s head.
async fn op_log(root: &Path) -> BTreeSet<String> {
    let repo = open(root).await;
    tokio::task::spawn_blocking(move || {
        pollster::block_on(repo.op_log(100_000))
            .unwrap()
            .into_iter()
            .map(|entry| entry.id.to_string())
            .collect()
    })
    .await
    .unwrap()
}

fn heads_json(dest: &Path, repo: &str) -> Vec<String> {
    let text = std::fs::read_to_string(dest.join("repos").join(repo).join(HEADS_FILE)).unwrap();
    serde_json::from_str(&text).unwrap()
}

fn live_heads(root: &Path) -> Vec<String> {
    read_op_heads(&root.join(".jj/repo"))
        .unwrap()
        .iter()
        .map(ToString::to_string)
        .collect()
}

/// Removes `path` as a lost machine would: on Linux, overlay workspaces
/// stay mounted after their daemon stops (R1.09), so the mounts under it go
/// first, as a reboot would take them.
fn remove(path: &Path) {
    unmount_under(path);
    match std::fs::remove_dir_all(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotADirectory => {
            std::fs::remove_file(path).unwrap();
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => panic!("remove {}: {error}", path.display()),
    }
}

/// `git gc --prune=@<seconds>` keeps what was written in the current
/// second; wait it out so `undo_window = 0s` covers everything so far.
async fn past_this_second() {
    tokio::time::sleep(Duration::from_millis(1100)).await;
}

/// `lines` lines `0`, `1`, ... as the writers write them.
fn lines(count: usize) -> String {
    (0..count).fold(String::new(), |mut text, line| {
        let _ = writeln!(text, "line {line}");
        text
    })
}

/// Appends `line N` to `load.txt` in `dir` every 50 ms until `stop`;
/// returns how many lines it wrote.
fn spawn_writer(dir: PathBuf, stop: Arc<AtomicBool>) -> tokio::task::JoinHandle<usize> {
    tokio::spawn(async move {
        let mut written = 0;
        while !stop.load(Ordering::Relaxed) {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("load.txt"))
                .unwrap();
            // One `write`: `writeln!` on a `File` writes each formatted piece
            // separately, and a snapshot between them captures a torn line.
            file.write_all(format!("line {written}\n").as_bytes())
                .unwrap();
            written += 1;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        written
    })
}

// 1
#[tokio::test(flavor = "multi_thread")]
async fn round_trip_under_load() {
    for backend in TestBackend::ALL {
        backend.announce();
        // The watcher stays on: snapshots run throughout the backup.
        let (daemon, repo) = fixture_with_on(backend, |_| {}).await;
        let mut created = Vec::new();
        for _ in 0..5 {
            created.push(create(&daemon, &repo.id, None).await);
        }
        let stop = Arc::new(AtomicBool::new(false));
        let writers: Vec<_> = created
            .iter()
            .map(|ws| spawn_writer(PathBuf::from(&ws.path), Arc::clone(&stop)))
            .collect();
        // At least a second of writes, and a watcher snapshot of each workspace
        // (the first waits out `watcher.min_interval`), before the backup.
        tokio::time::sleep(Duration::from_secs(1)).await;
        let deadline = Instant::now() + Duration::from_secs(30);
        while workspaces(&daemon, &repo.id)
            .await
            .iter()
            .any(|ws| ws.last_snapshot_operation_id.is_empty())
        {
            assert!(Instant::now() < deadline, "every workspace snapshots");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        // Every workspace's latest snapshot so far: the backup holds at least
        // these.
        let before: Vec<String> = workspaces(&daemon, &repo.id)
            .await
            .into_iter()
            .map(|ws| ws.last_snapshot_operation_id)
            .collect();
        let dest = daemon.tmp.path().join("backup");
        let (steps, manifest) = backup(&daemon, &dest, "").await;
        assert!(manifest.complete);
        assert_eq!(manifest.repos.len(), 1);
        assert!(
            steps
                .iter()
                .any(|step| step.step() == BackupStep::Operations),
            "{steps:?}"
        );
        let pause_ms = manifest.repos[0].pause_ms;
        eprintln!("pause under load on the small preset: {pause_ms} ms");
        let heads = heads_json(&dest, &repo.id);
        assert_eq!(heads, manifest.repos[0].op_heads);

        tokio::time::sleep(Duration::from_secs(1)).await;
        stop.store(true, Ordering::Relaxed);
        let mut written = std::collections::HashMap::new();
        for (ws, writer) in created.iter().zip(writers) {
            written.insert(ws.id.clone(), writer.await.unwrap());
        }
        let stopped = daemon.stop_keeping().await;
        let state_dir = stopped.config.paths.state_dir.clone();
        remove(&repo.root.join(".jj/repo"));
        remove(&state_dir.join("repos"));
        remove(&state_dir.join("reef.sqlite3"));

        let mut opts = options(&stopped.config, &state_dir);
        opts.force = true;
        let report = run_restore(&dest, opts).await.unwrap();
        assert_eq!(report.workspaces_kept, 5);
        assert_eq!(
            live_heads(&repo.root),
            heads,
            "the op heads are the backup's"
        );
        let restored_log = op_log(&repo.root).await;
        for op in &before {
            assert!(restored_log.contains(op), "the backup has snapshot {op}");
        }

        let started = Timestamp::now();
        let daemon = stopped.start().await;
        let repos = daemon.client.list_repositories().await.unwrap();
        assert_eq!(repos.len(), 1);
        assert_eq!(repos[0].id, repo.id);
        let restored = workspaces(&daemon, &repo.id).await;
        assert_eq!(restored.len(), 5, "{restored:?}");
        for ws in &restored {
            check_restored(&repo.root, ws, written[&ws.id], started).await;
        }
        let reclaimed = daemon
            .handle
            .state()
            .manager
            .leases()
            .tick_once()
            .await
            .unwrap();
        assert!(
            reclaimed.is_empty(),
            "the first tick reclaims nothing: {reclaimed:?}"
        );

        for ws in &restored {
            write(ws, "after.txt", "after the restore\n");
            let (commit, _) = snapshot(&daemon, &repo.id, ws).await;
            assert_ne!(commit, ws.commit_id);
            assert_eq!(
                file_at(&repo.root, &commit, "after.txt").await.as_deref(),
                Some("after the restore\n")
            );
        }
    }
}

/// One workspace of [`round_trip_under_load`] after the restore: active,
/// its lease past the restart grace, on its commit in the restored view,
/// holding some of what its writer wrote, in order, on disk too.
async fn check_restored(root: &Path, ws: &Workspace, written: usize, started: Timestamp) {
    assert_eq!(ws.state(), WorkspaceState::Active, "{ws:?}");
    let expires = millis_of(ws.lease.as_ref().unwrap().expires_at.as_ref().unwrap());
    assert!(
        expires >= started.0 + 5_000,
        "the lease has the restart grace: {expires} < {} + 5000",
        started.0
    );
    let in_view = open(root)
        .await
        .workspace_commit(&format!("reef-{}", ws.id))
        .unwrap();
    assert_eq!(
        in_view.commit_id.as_str(),
        ws.commit_id,
        "the restored view's commit"
    );
    // What the backup captured: some of what was written, in order.
    let captured = file_at(root, &ws.commit_id, "load.txt")
        .await
        .unwrap_or_default();
    let count = captured.lines().count();
    assert!(
        count >= 1,
        "a second of writes was snapshotted before the backup"
    );
    assert!(count <= written);
    assert_eq!(captured, lines(count));
    let on_disk = std::fs::read_to_string(Path::new(&ws.path).join("load.txt")).unwrap();
    assert_eq!(on_disk, captured, "the directory is the commit's");
}

// 2
#[tokio::test(flavor = "multi_thread")]
async fn manifest_is_consistent() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let ws = create(&daemon, &repo.id, None).await;
        for round in 0..3 {
            write(&ws, "round.txt", &format!("{round}\n"));
            snapshot(&daemon, &repo.id, &ws).await;
        }
        let dest = daemon.tmp.path().join("backup");
        let (_, manifest) = backup(&daemon, &dest, &repo.id).await;
        let entry = &manifest.repos[0];
        assert_eq!(entry.id, repo.id);
        assert!(!entry.colocated);
        assert!(entry.files > 0 && entry.bytes > 0);
        let copy = dest.join("repos").join(&repo.id).join("repo");
        let store = copy.join(op_store_dir(&copy).unwrap());
        for dir in ["operations", "views"] {
            assert!(store.join(dir).is_dir(), "{dir}");
        }
        if backend == GIT_ONLY {
            assert!(copy.join("store/git/objects").is_dir());
        } else {
            assert!(copy.join("store/reef/index.sqlite3").is_file());
            assert_eq!(
                std::fs::read_to_string(copy.join("store/reef/format")).unwrap(),
                "1\n"
            );
            let packs = std::fs::read_dir(copy.join("store/reef/packs"))
                .unwrap()
                .count();
            assert!(packs > 0, "no pack copied");
        }
        assert!(copy.join("index/type").is_file());
        assert_eq!(
            std::fs::read_dir(copy.join(index_dir(&copy).unwrap()).join("segments"))
                .unwrap()
                .count(),
            0,
            "the index is never backed up"
        );

        // Restored elsewhere, every head's ancestry and every workspace's
        // commit is there.
        let elsewhere = daemon.tmp.path().join("elsewhere");
        let root = daemon.tmp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let mut opts = options(&daemon.config, &elsewhere);
        opts.root = Some(root.clone());
        opts.repo = Some(repo.id.parse::<RepoId>().unwrap());
        run_restore(&dest, opts).await.unwrap();
        let restored_log = op_log(&root).await;
        for head in &entry.op_heads {
            assert!(restored_log.contains(head), "{head}");
        }
        let db = reef_daemon::db::Db::open(&elsewhere.join("reef.sqlite3")).unwrap();
        let elsewhere = std::fs::canonicalize(&elsewhere).unwrap();
        let rows = db.workspaces(None, &[]).unwrap();
        assert_eq!(rows.len(), 1);
        for row in rows {
            assert!(has_commit(&root, &row.commit_id).await, "{}", row.commit_id);
            // Both spellings of the old state directory moved: the configured
            // `/tmp/...` of the state dir, the canonical `/private/tmp/...` of
            // the workspace path (on macOS).
            assert!(row.path.starts_with(&elsewhere), "{}", row.path.display());
            assert!(
                row.state_dir.starts_with(&elsewhere),
                "{}",
                row.state_dir.display()
            );
        }
    }
}

// 3
#[tokio::test(flavor = "multi_thread")]
async fn incomplete_backup_is_refused() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let dest = daemon.tmp.path().join("backup");
        backup(&daemon, &dest, &repo.id).await;
        let path = dest.join(MANIFEST_FILE);
        let mut manifest: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        manifest.as_object_mut().unwrap().remove("complete");
        std::fs::write(&path, manifest.to_string()).unwrap();

        let into = daemon.tmp.path().join("restored");
        let error = run_restore(&dest, options(&daemon.config, &into))
            .await
            .unwrap_err();
        assert!(matches!(error, RestoreError::Incomplete(_)), "{error:?}");
        assert!(
            error.to_string().contains(&path.display().to_string()),
            "{error}"
        );
        assert!(!into.join("reef.sqlite3").exists(), "nothing was written");
    }
}

// 4
#[tokio::test(flavor = "multi_thread")]
async fn newer_live_repo_is_refused() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let ws = create(&daemon, &repo.id, None).await;
        let dest = daemon.tmp.path().join("backup");
        backup(&daemon, &dest, &repo.id).await;
        write(&ws, "later.txt", "after the backup\n");
        let (_, later_op) = snapshot(&daemon, &repo.id, &ws).await;
        assert_ne!(later_op, "");
        let stopped = daemon.stop_keeping().await;
        let state_dir = stopped.config.paths.state_dir.clone();

        let error = run_restore(&dest, options(&stopped.config, &state_dir))
            .await
            .unwrap_err();
        assert!(matches!(error, RestoreError::NewerLive { .. }), "{error:?}");
        assert_eq!(error.kind(), ErrorKind::Conflict);
        assert!(
            op_log(&repo.root).await.contains(&later_op),
            "nothing changed"
        );

        let mut opts = options(&stopped.config, &state_dir);
        opts.force = true;
        let report = run_restore(&dest, opts).await.unwrap();
        assert!(
            !op_log(&repo.root).await.contains(&later_op),
            "the later operation is gone"
        );
        assert_eq!(live_heads(&repo.root), heads_json(&dest, &repo.id));
        assert_eq!(
            report.replaced.len(),
            2,
            "the old database and .jj/repo: {report:?}"
        );
        for path in &report.replaced {
            assert!(path.exists(), "{} is kept", path.display());
        }

        // The directory survived, with a working copy written at the operation
        // that is gone: the workspace still snapshots, and what is on disk (the
        // edit after the backup) is its next snapshot.
        let daemon = stopped.start().await;
        daemon.handle.state().manager.scheduler().pause_watcher();
        let restored = workspaces(&daemon, &repo.id).await;
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].state(), WorkspaceState::Active);
        let (commit, _) = snapshot(&daemon, &repo.id, &restored[0]).await;
        assert_eq!(
            file_at(&repo.root, &commit, "later.txt").await.as_deref(),
            Some("after the backup\n")
        );
    }
}

// 5
#[tokio::test(flavor = "multi_thread")]
async fn quiesce_blocks_writes_and_auto_resumes() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let ws = create(&daemon, &repo.id, None).await;
        let lease = ws.lease.clone().unwrap();
        let grace_ms = i64::try_from(daemon.config.file.lease.grace.as_millis()).unwrap();
        let quiesced = daemon
            .client
            .quiesce("", Duration::from_millis(2000))
            .await
            .unwrap();
        let begun = Instant::now();
        assert_ne!(quiesced.token, "");

        write(&ws, "quiet.txt", "written while quiesced\n");
        let snapshotting = tokio::spawn({
            let client = daemon.client.clone();
            let (repo, ws) = (repo.id.clone(), ws.id.clone());
            async move { client.snapshot_workspace(&repo, &ws, "").await }
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(
            !snapshotting.is_finished(),
            "the snapshot waits for the resume"
        );
        let error = daemon
            .client
            .renew_lease(&repo.id, &ws.id, &lease.id)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unavailable, "{error:?}");

        tokio::time::sleep(Duration::from_millis(2500).saturating_sub(begun.elapsed())).await;
        let snapshot = tokio::time::timeout(Duration::from_secs(10), snapshotting)
            .await
            .expect("the snapshot finishes after the auto-resume")
            .unwrap()
            .unwrap();
        assert!(snapshot.changed);
        let resumed_at = millis_of(quiesced.auto_resume_at.as_ref().unwrap());
        let inspected = daemon
            .client
            .inspect_workspace(&repo.id, &ws.id, false)
            .await
            .unwrap()
            .workspace
            .unwrap();
        let expires = millis_of(inspected.lease.unwrap().expires_at.as_ref().unwrap());
        assert!(
            expires >= resumed_at + grace_ms - 100,
            "every lease has lease.grace after the resume: {expires} < {resumed_at} + {grace_ms}"
        );
        daemon
            .client
            .renew_lease(&repo.id, &ws.id, &lease.id)
            .await
            .unwrap();
    }
}

// 6
#[tokio::test(flavor = "multi_thread")]
async fn resume_token_is_checked() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, _repo) = fixture_on(backend).await;
        let quiesced = daemon.client.quiesce("", Duration::ZERO).await.unwrap();
        let error = daemon.client.resume("0000000000000000").await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::NotFound, "{error:?}");
        let error = daemon.client.quiesce("", Duration::ZERO).await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unavailable, "{error:?}");
        let dest = daemon.tmp.path().join("backup");
        let error = daemon.client.backup(&dest, "").await;
        let refused = match error {
            Err(error) => error,
            Ok(mut stream) => stream.message().await.map_err(Into::into).unwrap_err(),
        };
        assert_eq!(
            refused.kind(),
            ErrorKind::Unavailable,
            "a backup waits its turn too"
        );

        let resumed = daemon.client.resume(&quiesced.token).await.unwrap();
        assert!(resumed.paused_ms < 60_000);
        let again = daemon.client.quiesce("", Duration::ZERO).await.unwrap();
        daemon.client.resume(&again.token).await.unwrap();
    }
}

// 7
#[tokio::test(flavor = "multi_thread")]
async fn restore_to_new_root() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let dest = daemon.tmp.path().join("backup");
        backup(&daemon, &dest, "").await;
        let root = daemon.tmp.path().join("new-root");
        std::fs::create_dir(&root).unwrap();
        let into = daemon.tmp.path().join("new-state");
        let mut opts = options(&daemon.config, &into);
        opts.root = Some(root.clone());
        let report = run_restore(&dest, opts).await.unwrap();
        assert!(report.default_workspace_recreated);

        assert!(root.join(".jj/repo").is_dir());
        assert_eq!(
            std::fs::read_to_string(root.join(".jj/working_copy/type")).unwrap(),
            "local"
        );
        // The files of the default workspace's commit.
        let tracked = |dir: &Path| -> BTreeSet<PathBuf> {
            walkdir::WalkDir::new(dir)
                .into_iter()
                .filter_entry(|entry| entry.file_name() != ".jj")
                .map(Result::unwrap)
                .filter(|entry| !entry.file_type().is_dir())
                .map(|entry| entry.path().strip_prefix(dir).unwrap().to_owned())
                .collect()
        };
        // The original root also has ignored files (`target/`), never
        // committed.
        let files = tracked(&root);
        assert!(files.is_subset(&tracked(&repo.root)));
        let committed = open(&repo.root).await.tracked_file_count().unwrap();
        assert_eq!(u64::try_from(files.len()).unwrap(), committed);
        let db = reef_daemon::db::Db::open(&into.join("reef.sqlite3")).unwrap();
        let record = db.repository(repo.id.parse().unwrap()).unwrap();
        assert_eq!(record.root, std::fs::canonicalize(&root).unwrap());

        // The jj CLI refuses a Reef store (ADR 0128 decision 6), so this
        // git-only block runs on GIT_ONLY only.
        if backend == GIT_ONLY {
            match std::process::Command::new("jj")
                .args(["status", "--no-pager"])
                .current_dir(&root)
                .env("JJ_CONFIG", "/dev/null")
                .env("JJ_USER", "Reef Test")
                .env("JJ_EMAIL", "reef-test@example.com")
                .output()
            {
                Ok(output) => assert!(
                    output.status.success(),
                    "jj status: {}",
                    String::from_utf8_lossy(&output.stderr)
                ),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    eprintln!("skipped: jj status: jj not on PATH");
                }
                Err(error) => panic!("run jj: {error}"),
            }
        }
    }
}

// 8
#[tokio::test(flavor = "multi_thread")]
async fn colocated_repo_round_trips() {
    GIT_ONLY.announce();
    logs();
    let daemon = TestDaemon::start_with(brief_config).await;
    daemon.handle.state().manager.scheduler().pause_watcher();
    let root = daemon.tmp.path().join("colocated");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("a.txt"), "a\n").unwrap();
    let at = root.clone();
    tokio::task::spawn_blocking(move || {
        let mut repo = pollster::block_on(Repo::init_colocated_git(&at, &test_settings())).unwrap();
        pollster::block_on(repo.snapshot("snapshot")).unwrap();
    })
    .await
    .unwrap();
    let registered = daemon
        .client
        .register_repository(&root, IfNotJj::Fail)
        .await
        .unwrap();
    let repo = registered.repository.unwrap().id;
    let root = std::fs::canonicalize(&root).unwrap();
    let ws = create(&daemon, &repo, None).await;
    write(&ws, "b.txt", "b\n");
    let (commit, _) = snapshot(&daemon, &repo, &ws).await;

    let dest = daemon.tmp.path().join("backup");
    let (_, manifest) = backup(&daemon, &dest, &repo).await;
    assert!(manifest.repos[0].colocated);
    let git = dest.join("repos").join(&repo).join("git");
    assert!(git.join("objects").is_dir(), ".git/objects was copied");
    assert!(git.join("HEAD").is_file());
    assert!(!git.join("index").exists(), "git's index is left out");
    let stopped = daemon.stop_keeping().await;
    let state_dir = stopped.config.paths.state_dir.clone();
    remove(&root.join(".jj/repo"));
    remove(&root.join(".git"));
    remove(&state_dir.join("repos"));

    let mut opts = options(&stopped.config, &state_dir);
    opts.force = true;
    run_restore(&dest, opts).await.unwrap();
    assert!(root.join(".git/objects").is_dir());
    let reopened = open(&root).await;
    assert!(reopened.is_colocated());
    drop(reopened);
    assert_eq!(
        file_at(&root, &commit, "b.txt").await.as_deref(),
        Some("b\n")
    );

    let daemon = stopped.start().await;
    let restored = workspaces(&daemon, &repo).await;
    assert_eq!(restored.len(), 1);
    assert_eq!(restored[0].state(), WorkspaceState::Active);
    assert_eq!(restored[0].commit_id, commit);
    assert_eq!(
        std::fs::read_to_string(Path::new(&restored[0].path).join("b.txt")).unwrap(),
        "b\n"
    );
}

// 9
#[tokio::test(flavor = "multi_thread")]
async fn gc_respects_retention() {
    for backend in TestBackend::ALL {
        backend.announce();
        for (retention, kept) in [(Duration::from_hours(1), true), (Duration::ZERO, false)] {
            let (daemon, repo) = fixture_with_on(backend, |config| {
                config.file.gc.undo_window = Duration::ZERO;
                config.file.backup.retention = retention;
            })
            .await;
            daemon.handle.state().manager.scheduler().pause_watcher();
            let ws = create(&daemon, &repo.id, None).await;
            write(&ws, "a.txt", &"first\n".repeat(1000));
            let (hidden, _) = snapshot(&daemon, &repo.id, &ws).await;
            backup(&daemon, &daemon.tmp.path().join("backup"), &repo.id).await;
            write(&ws, "b.txt", &"second\n".repeat(1000));
            snapshot(&daemon, &repo.id, &ws).await;
            write(&ws, "c.txt", &"third\n".repeat(1000));
            snapshot(&daemon, &repo.id, &ws).await;
            past_this_second().await;

            let report = daemon
                .client
                .collect_garbage(&repo.id, false)
                .await
                .unwrap()
                .reports
                .remove(0);
            assert_eq!(report.jj_error, "", "{report:?}");
            assert_eq!(
                has_commit(&repo.root, &hidden).await,
                kept,
                "retention {retention:?}: the commit hidden after the backup"
            );
        }
    }
}

// 10
#[tokio::test(flavor = "multi_thread")]
async fn rematerialize_on_demand() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let a = create(&daemon, &repo.id, None).await;
        write(&a, "a.txt", "a\n");
        let (a_commit, _) = snapshot(&daemon, &repo.id, &a).await;
        // On a's change, so a second tree.
        let b = create(
            &daemon,
            &repo.id,
            Some(create_workspace_request::Start::NewOn(a.change_id.clone())),
        )
        .await;
        // On the default start again: a's first tree, shared.
        let c = create(&daemon, &repo.id, None).await;
        let dest = daemon.tmp.path().join("backup");
        backup(&daemon, &dest, &repo.id).await;
        let stopped = daemon.stop_keeping().await;
        let state_dir = stopped.config.paths.state_dir.clone();
        remove(&state_dir.join("repos"));
        let mut opts = options(&stopped.config, &state_dir);
        opts.force = true;
        run_restore(&dest, opts).await.unwrap();
        for ws in [&a, &b, &c] {
            assert!(
                !Path::new(&ws.path).exists(),
                "no directory before the start"
            );
        }

        let daemon = stopped.start().await;
        let state = daemon.handle.state();
        assert_eq!(state.db.meta(META_REMATERIALIZE_PENDING).unwrap(), None);
        let restored = workspaces(&daemon, &repo.id).await;
        assert_eq!(restored.len(), 3);
        for ws in &restored {
            assert_eq!(
                ws.state(),
                WorkspaceState::Active,
                "none is reclaimed: {ws:?}"
            );
            assert!(Path::new(&ws.path).is_dir());
            assert!(
                logs().has_line(&[
                    "workspace rematerialized after a restore",
                    &format!("workspace_id={}", ws.id),
                ]),
                "the start-up pass logs each one"
            );
        }
        let a_restored = restored.iter().find(|ws| ws.id == a.id).unwrap();
        assert_eq!(a_restored.commit_id, a_commit);
        assert_eq!(
            std::fs::read_to_string(Path::new(&a_restored.path).join("a.txt")).unwrap(),
            "a\n"
        );
        let trees: BTreeSet<String> = state
            .db
            .workspaces(None, &[])
            .unwrap()
            .into_iter()
            .map(|row| row.base_tree_id)
            .collect();
        let bases = state.db.bases(repo.id.parse().unwrap()).unwrap();
        assert_eq!(bases.len(), trees.len(), "one base per distinct tree");
        assert_eq!(trees.len(), 2, "{trees:?}");
    }
}

// The pause of step 3 on the medium preset, against the brief's 100 ms.
// Run with `cargo test --release -p reef-daemon --test backup -- --ignored
// --nocapture`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "manual measurement on the medium preset; prints its numbers"]
#[allow(
    clippy::print_stderr,
    reason = "a manual measurement prints its numbers"
)]
async fn medium_pause_is_short() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) =
            TestDaemon::with_synthetic_repo_and_on(backend, Preset::Medium, brief_config).await;
        daemon.handle.state().manager.scheduler().pause_watcher();
        let ws = create(&daemon, &repo.id, None).await;
        for round in 0..200 {
            write(&ws, "round.txt", &format!("{round}\n"));
            snapshot(&daemon, &repo.id, &ws).await;
        }
        let began = SystemTime::now();
        let dest = daemon.tmp.path().join("backup");
        let (_, manifest) = backup(&daemon, &dest, &repo.id).await;
        let entry = &manifest.repos[0];
        eprintln!(
            "medium: pause {} ms, {} files, {} bytes, backup {} ms, {} operations",
            entry.pause_ms,
            entry.files,
            entry.bytes,
            began.elapsed().unwrap().as_millis(),
            op_log(&repo.root).await.len()
        );
        assert!(entry.pause_ms < 100, "pause {} ms", entry.pause_ms);
    }
}

/// A restore is offline and never uses a socket, so a state directory too
/// deep for the default one (`<state>/daemon.sock` over the 103-byte limit)
/// is restorable; the daemon there takes `REEF_SOCKET` or the config file's.
#[tokio::test(flavor = "multi_thread")]
async fn restore_into_a_deep_state_directory() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, _repo) = fixture_on(backend).await;
        let dest = daemon.tmp.path().join("backup");
        backup(&daemon, &dest, "").await;
        let into = daemon.tmp.path().join("deep".repeat(30)).join("state");
        assert!(into.join("daemon.sock").as_os_str().len() > 103);
        let report = run_restore(&dest, options(&daemon.config, &into))
            .await
            .unwrap();
        assert_eq!(report.repos.len(), 1, "{report:?}");
        assert!(into.join("reef.sqlite3").is_file());
    }
}

/// RX.01 test 5 (S-01): a destination that exists empty with group and
/// other bits is tightened to `0700`, and the database copy is `0600`
/// whatever the umask.
#[tokio::test(flavor = "multi_thread")]
async fn backup_dir_and_database_are_private() {
    use std::os::unix::fs::PermissionsExt as _;

    for backend in TestBackend::ALL {
        backend.announce();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;
        let (daemon, repo) = fixture_on(backend).await;
        let dest = daemon.tmp.path().join("backup");
        std::fs::create_dir(&dest).unwrap();
        std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o755)).unwrap();
        backup(&daemon, &dest, &repo.id).await;
        assert_eq!(mode(&dest), 0o700);
        assert_eq!(mode(&dest.join("reef.sqlite3")), 0o600);
    }
}

/// A stray `op_heads/reef/heads` in a repository of jj's layout, as a hand-merged copy leaves
/// one, does not change which heads a backup reads: `op_heads/type` names the directory.
#[tokio::test(flavor = "multi_thread")]
async fn a_stray_reef_heads_directory_does_not_hide_the_heads() {
    GIT_ONLY.announce();
    let (daemon, repo) = fixture_on(GIT_ONLY).await;
    let op_heads = repo.root.join(".jj/repo/op_heads");
    std::fs::create_dir_all(op_heads.join("reef/heads")).unwrap();
    let mut heads: Vec<String> = std::fs::read_dir(op_heads.join("heads"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name != "lock")
        .collect();
    heads.sort();
    assert_eq!(heads.len(), 1, "{heads:?}");

    let dest = daemon.tmp.path().join("backup");
    let (_, manifest) = backup(&daemon, &dest, &repo.id).await;
    assert_eq!(manifest.repos[0].op_heads, heads);
}

fn remove_empty_dirs(dir: &Path) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            remove_empty_dirs(&path);
            // Fails, and keeps the directory, when anything is left in it.
            let _ = std::fs::remove_dir(&path);
        }
    }
}

/// R4.03 PR 7 (ADR 0128 decision 11): a Reef-backend repository's backup
/// copies the Reef index and packs, and restoring it reads the copied
/// `store/type`, brings every object back with `on_store` 0, and serves the
/// same workspace and file again.
#[tokio::test(flavor = "multi_thread")]
async fn a_reef_backend_repository_restores() {
    let (daemon, repo) = fixture_on(TestBackend::Reef).await;
    let ws = create(&daemon, &repo.id, None).await;
    write(&ws, "reef.txt", "a reef-backed file\n");
    let (commit, _) = snapshot(&daemon, &repo.id, &ws).await;
    let dest = daemon.tmp.path().join("backup");
    let (_, manifest) = backup(&daemon, &dest, &repo.id).await;
    assert!(!manifest.repos[0].colocated);
    let copied = dest.join("repos").join(&repo.id).join("repo");
    assert_eq!(
        std::fs::read_to_string(copied.join("store/type"))
            .unwrap()
            .trim(),
        "reef"
    );
    let back_index = copied.join("store/reef/index.sqlite3");
    assert!(back_index.is_file(), "the Reef index was copied");
    let packs = std::fs::read_dir(copied.join("store/reef/packs"))
        .unwrap()
        .count();
    assert!(packs > 0, "the Reef packs were copied");
    // The copy keeps Reef's heads directory, or a restored repository would not open.
    let mut copied_heads: Vec<String> = std::fs::read_dir(copied.join("op_heads/reef/heads"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    copied_heads.sort();
    assert_eq!(copied_heads, live_heads(&repo.root));
    assert!(!copied.join("op_heads/heads").exists());
    // Reef's operation store too, and nothing where jj keeps a git repository's.
    let operations = std::fs::read_dir(copied.join("op_store/reef/operations")).unwrap();
    assert!(operations.count() > 0, "no operation copied");
    assert!(!copied.join("op_store/operations").exists());

    // Mark every copied object on_store = 1, so restore must clear the
    // flags itself (not merely inherit the backup's).
    {
        let conn = rusqlite::Connection::open(&back_index).unwrap();
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM objects", [], |row| row.get(0))
            .unwrap();
        assert!(rows > 0);
        conn.execute("UPDATE objects SET on_store = 1", []).unwrap();
    }

    // As a copy that drops empty directories leaves the backup: its index holds no file.
    remove_empty_dirs(&copied);
    assert!(!copied.join("index/reef").exists());

    let stopped = daemon.stop_keeping().await;
    let state_dir = stopped.config.paths.state_dir.clone();
    remove(&repo.root.join(".jj/repo"));
    remove(&state_dir.join("repos"));
    let mut opts = options(&stopped.config, &state_dir);
    opts.force = true;
    let report = run_restore(&dest, opts).await.unwrap();
    assert_eq!(report.repos.len(), 1, "{report:?}");

    let restored = repo.root.join(".jj/repo/store/reef/index.sqlite3");
    let conn = rusqlite::Connection::open(&restored).unwrap();
    let total: i64 = conn
        .query_row("SELECT COUNT(*) FROM objects", [], |row| row.get(0))
        .unwrap();
    let on_store: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM objects WHERE on_store != 0",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!repo.root.join(".jj/repo/op_heads/heads").exists());
    assert!(total > 0, "objects came back");
    assert_eq!(on_store, 0, "every restored object has on_store 0");
    drop(conn);

    let daemon = stopped.start().await;
    let restored = workspaces(&daemon, &repo.id).await;
    assert_eq!(restored.len(), 1);
    assert_eq!(restored[0].state(), WorkspaceState::Active);
    assert_eq!(restored[0].commit_id, commit);
    assert_eq!(
        std::fs::read_to_string(Path::new(&restored[0].path).join("reef.txt")).unwrap(),
        "a reef-backed file\n"
    );
}

/// Every file and link under `dirs`, links not followed: a file's bytes, a
/// link's target.
fn tree(dirs: &[&Path]) -> BTreeMap<PathBuf, Vec<u8>> {
    dirs.iter()
        .flat_map(|dir| walkdir::WalkDir::new(dir).follow_root_links(false))
        .map(Result::unwrap)
        .filter(|entry| !entry.file_type().is_dir())
        .map(|entry| {
            let path = entry.into_path();
            let contents = match std::fs::read_link(&path) {
                Ok(target) => format!("link to {}", target.display()).into_bytes(),
                Err(_) => std::fs::read(&path).unwrap(),
            };
            (path, contents)
        })
        .collect()
}

#[track_caller]
fn assert_unchanged(before: &BTreeMap<PathBuf, Vec<u8>>, after: &BTreeMap<PathBuf, Vec<u8>>) {
    let changed: BTreeSet<&PathBuf> = before
        .keys()
        .chain(after.keys())
        .filter(|path| before.get(*path) != after.get(*path))
        .collect();
    assert!(changed.is_empty(), "changed: {changed:#?}");
}

fn git(at: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(at)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// A daemon and a colocated repository at `tmp/colocated`, not registered.
async fn colocated() -> (TestDaemon, PathBuf) {
    GIT_ONLY.announce();
    logs();
    let daemon = TestDaemon::start_with(brief_config).await;
    daemon.handle.state().manager.scheduler().pause_watcher();
    let root = colocated_at(&daemon.tmp.path().join("colocated")).await;
    (daemon, root)
}

async fn colocated_at(root: &Path) -> PathBuf {
    std::fs::create_dir(root).unwrap();
    std::fs::write(root.join("a.txt"), "a\n").unwrap();
    let at = root.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut repo = pollster::block_on(Repo::init_colocated_git(&at, &test_settings())).unwrap();
        pollster::block_on(repo.snapshot("snapshot")).unwrap();
    })
    .await
    .unwrap();
    std::fs::canonicalize(root).unwrap()
}

/// Registers `root` and snapshots a second file in a workspace; returns the
/// repository's id and that commit.
async fn register_with_work(daemon: &TestDaemon, root: &Path) -> (String, String) {
    let registered = daemon
        .client
        .register_repository(root, IfNotJj::Fail)
        .await
        .unwrap();
    let repo = registered.repository.unwrap().id;
    let ws = create(daemon, &repo, None).await;
    write(&ws, "b.txt", "b\n");
    let (commit, _) = snapshot(daemon, &repo, &ws).await;
    (repo, commit)
}

/// Moves `root/<inner>` to `tmp/moved` and leaves a link to it in its place.
fn link_out(daemon: &TestDaemon, root: &Path, inner: &str, relative: bool) -> PathBuf {
    let path = root.join(inner);
    let tmp = std::fs::canonicalize(daemon.tmp.path()).unwrap();
    let moved = tmp.join("moved");
    std::fs::rename(&path, &moved).unwrap();
    let target = if relative {
        let up = "../".repeat(Path::new(inner).components().count());
        Path::new(&up).join("moved")
    } else {
        moved.clone()
    };
    std::os::unix::fs::symlink(target, &path).unwrap();
    moved
}

/// #761: a repository with a link at `inner` backs up without a change to the
/// live files, and the backup restores into an empty place as a whole
/// repository.
async fn a_linked_directory_backs_up_and_restores(inner: &str, relative: bool) {
    let (daemon, root) = colocated().await;
    let moved = link_out(&daemon, &root, inner, relative);
    let (repo, commit) = register_with_work(&daemon, &root).await;

    let before = tree(&[&root, &moved]);
    let dest = daemon.tmp.path().join("backup");
    backup(&daemon, &dest, &repo).await;
    assert_unchanged(&before, &tree(&[&root, &moved]));

    let new_root = daemon.tmp.path().join("new-root");
    std::fs::create_dir(&new_root).unwrap();
    let mut opts = options(&daemon.config, &daemon.tmp.path().join("new-state"));
    opts.root = Some(new_root.clone());
    run_restore(&dest, opts).await.unwrap();
    assert_unchanged(&before, &tree(&[&root, &moved]));
    let links: Vec<PathBuf> = walkdir::WalkDir::new(&new_root)
        .into_iter()
        .map(Result::unwrap)
        .filter(walkdir::DirEntry::path_is_symlink)
        .map(walkdir::DirEntry::into_path)
        .collect();
    assert!(links.is_empty(), "{links:?}");
    git(&new_root, &["fsck", "--full", "--strict"]);
    assert_eq!(
        file_at(&new_root, &commit, "b.txt").await.as_deref(),
        Some("b\n")
    );
}

macro_rules! linked_directory_tests {
    ($($name:ident: $inner:literal, $relative:literal;)*) => {$(
        #[tokio::test(flavor = "multi_thread")]
        async fn $name() {
            a_linked_directory_backs_up_and_restores($inner, $relative).await;
        }
    )*};
}

linked_directory_tests! {
    linked_git_absolute: ".git", false;
    linked_git_relative: ".git", true;
    linked_git_objects_absolute: ".git/objects", false;
    linked_git_objects_relative: ".git/objects", true;
    linked_op_store_absolute: ".jj/repo/op_store", false;
    linked_op_store_relative: ".jj/repo/op_store", true;
    linked_store_extra_absolute: ".jj/repo/store/extra", false;
    linked_store_extra_relative: ".jj/repo/store/extra", true;
}

/// A link deeper in `.git/objects` is copied as a link: the backup deletes
/// nothing, does not hold what is behind it, and a restore says so.
#[tokio::test(flavor = "multi_thread")]
async fn a_linked_directory_inside_objects_is_kept_and_refused_at_restore() {
    for relative in [false, true] {
        let (daemon, root) = colocated().await;
        let (repo, _) = register_with_work(&daemon, &root).await;
        git(&root, &["repack", "-a", "-d"]);
        std::fs::write(root.join("loose.txt"), "loose\n").unwrap();
        git(&root, &["hash-object", "-w", "loose.txt"]);
        let two_digit = std::fs::read_dir(root.join(".git/objects"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .find(|name| name.len() == 2)
            .expect("a loose object");

        for name in ["pack", two_digit.as_str()] {
            let inner = format!(".git/objects/{name}");
            let moved = link_out(&daemon, &root, &inner, relative);
            let before = tree(&[&root, &moved]);
            assert!(before.keys().any(|path| path.starts_with(&moved)));
            let dest = daemon.tmp.path().join(format!("backup-{name}"));
            backup(&daemon, &dest, &repo).await;
            assert_unchanged(&before, &tree(&[&root, &moved]));

            let mut opts = options(&daemon.config, &daemon.tmp.path().join("new-state"));
            let new_root = daemon.tmp.path().join("new-root");
            std::fs::create_dir_all(&new_root).unwrap();
            opts.root = Some(new_root.clone());
            let error = run_restore(&dest, opts).await.unwrap_err().to_string();
            assert!(error.contains(&format!("git/objects/{name}")), "{error}");
            assert_unchanged(&before, &tree(&[&root, &moved]));
            assert_eq!(std::fs::read_dir(&new_root).unwrap().count(), 0);

            std::fs::remove_file(root.join(&inner)).unwrap();
            std::fs::rename(&moved, root.join(&inner)).unwrap();
        }
    }
}

/// #761: a backup that holds a link where it should hold data, as reef 0.5.1
/// wrote for a linked repository, is refused before anything changes.
#[tokio::test(flavor = "multi_thread")]
async fn a_backup_holding_a_link_is_refused_and_changes_nothing() {
    let (daemon, root) = colocated().await;
    let (repo, _) = register_with_work(&daemon, &root).await;
    let other_root = colocated_at(&daemon.tmp.path().join("other")).await;
    let (other, _) = register_with_work(&daemon, &other_root).await;
    let dest = daemon.tmp.path().join("backup");
    backup(&daemon, &dest, "").await;
    let unrelated = daemon.tmp.path().join("unrelated");
    std::fs::create_dir(&unrelated).unwrap();
    std::fs::write(unrelated.join("exclude"), "keep me\n").unwrap();
    let stopped = daemon.stop_keeping().await;
    let state_dir = stopped.config.paths.state_dir.clone();
    let held = dest.join("repos").join(&repo);

    for (inner, target) in [
        ("git", root.join(".git")),
        ("git/objects", root.join(".git/objects")),
        ("repo/op_store", root.join(".jj/repo/op_store")),
        ("repo/store/extra", root.join(".jj/repo/store/extra")),
        ("repo/store/type", root.join(".jj/repo/store/type")),
        ("git/HEAD", root.join(".git/HEAD")),
        ("git/HEAD", PathBuf::from("refs/../../gone")),
        ("git/refs", unrelated.clone()),
        ("git/refs/heads", unrelated.clone()),
        ("git/objects/pack", root.join(".git/objects/pack")),
        ("git/shallow", unrelated.join("exclude")),
        ("git", PathBuf::from("../../../colocated/.git")),
        ("git/objects", stopped.tmp.path().join("gone")),
    ] {
        let link = held.join(inner);
        let aside = stopped.tmp.path().join("aside");
        // The backup has no `shallow`: the repository is not a shallow clone.
        let had = std::fs::rename(&link, &aside).is_ok();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let before = tree(&[&root, &state_dir, &unrelated]);
        for force in [false, true] {
            let mut opts = options(&stopped.config, &state_dir);
            opts.force = force;
            let error = run_restore(&dest, opts).await.unwrap_err();
            assert!(
                matches!(&error, RestoreError::BackupLink { .. }),
                "{inner} force={force}: {error:?}"
            );
            assert!(error.to_string().contains(inner), "{error}");
            assert_unchanged(&before, &tree(&[&root, &state_dir, &unrelated]));
        }
        std::fs::remove_file(&link).unwrap();
        if had {
            std::fs::rename(&aside, &link).unwrap();
        }
    }

    std::fs::rename(held.join("git/refs"), stopped.tmp.path().join("aside")).unwrap();
    std::os::unix::fs::symlink(&unrelated, held.join("git/refs")).unwrap();
    let mut opts = options(&stopped.config, &state_dir);
    opts.force = true;
    opts.repo = Some(other.parse().unwrap());
    let report = run_restore(&dest, opts).await.unwrap();
    assert_eq!(report.repos.len(), 1);
}

/// What `tmp/outside` holds and the links to it from `.git`: a linked config
/// and exclude file, a tool's directory, and a submodule's hook and objects.
fn link_what_is_not_data(daemon: &TestDaemon, root: &Path) -> (PathBuf, Vec<(PathBuf, PathBuf)>) {
    let outside = std::fs::canonicalize(daemon.tmp.path())
        .unwrap()
        .join("outside");
    std::fs::create_dir_all(outside.join("tool")).unwrap();
    std::fs::create_dir_all(outside.join("module-objects")).unwrap();
    std::fs::create_dir_all(root.join(".git/modules/x/hooks")).unwrap();
    std::fs::rename(root.join(".git/config"), outside.join("config")).unwrap();
    std::fs::rename(root.join(".git/info/exclude"), outside.join("exclude")).unwrap();
    std::fs::write(outside.join("pre-commit"), "#!/bin/sh\n").unwrap();
    std::fs::write(outside.join("tool/state"), "tool state\n").unwrap();
    std::fs::write(outside.join("module-objects/object"), "object\n").unwrap();
    let links = [
        (".git/config", "config"),
        (".git/info/exclude", "exclude"),
        (".git/modules/x/hooks/pre-commit", "pre-commit"),
        (".git/modules/x/objects", "module-objects"),
        (".git/tool", "tool"),
    ]
    .map(|(inner, target)| (PathBuf::from(inner), outside.join(target)));
    for (inner, target) in &links {
        std::os::unix::fs::symlink(target, root.join(inner)).unwrap();
    }
    (outside, links.to_vec())
}

/// A link that does not stand where the repository's data belongs is restored
/// as a link and named, over the live repository and into an empty place.
#[tokio::test(flavor = "multi_thread")]
async fn a_link_that_is_not_repository_data_restores_and_is_named() {
    let (daemon, root) = colocated().await;
    let (outside, links) = link_what_is_not_data(&daemon, &root);
    let (repo, _) = register_with_work(&daemon, &root).await;
    let behind = tree(&[&outside]);
    let dest = daemon.tmp.path().join("backup");
    backup(&daemon, &dest, &repo).await;
    assert_unchanged(&behind, &tree(&[&outside]));

    let stopped = daemon.stop_keeping().await;
    let new_root = stopped.tmp.path().join("new-root");
    std::fs::create_dir(&new_root).unwrap();
    let mut over_live = options(&stopped.config, &stopped.config.paths.state_dir);
    over_live.force = true;
    let mut into_empty = options(&stopped.config, &stopped.tmp.path().join("new-state"));
    into_empty.root = Some(new_root.clone());
    for (at, opts) in [(&root, over_live), (&new_root, into_empty)] {
        let report = run_restore(&dest, opts).await.unwrap();
        assert_unchanged(&behind, &tree(&[&outside]));
        assert_eq!(report.warnings.len(), links.len(), "{:#?}", report.warnings);
        for ((inner, target), warning) in links.iter().zip(&report.warnings) {
            assert_eq!(&std::fs::read_link(at.join(inner)).unwrap(), target);
            let held = Path::new("git").join(inner.strip_prefix(".git").unwrap());
            assert!(warning.contains(held.to_str().unwrap()), "{warning}");
            assert!(warning.contains("does not hold what is there"), "{warning}");
        }
        git(at, &["fsck", "--full", "--strict"]);
    }
}

/// Where a link that is not repository data stands in the backup and a real
/// file or directory is live, the live one is kept and named: a config link
/// that leads nowhere never replaces a real `.git/config`.
#[tokio::test(flavor = "multi_thread")]
async fn a_live_file_or_directory_wins_over_a_link_that_is_not_data() {
    let (daemon, root) = colocated().await;
    let outside = std::fs::canonicalize(daemon.tmp.path())
        .unwrap()
        .join("outside");
    std::fs::create_dir_all(outside.join("info")).unwrap();
    std::fs::create_dir_all(outside.join("hooks")).unwrap();
    std::fs::create_dir_all(root.join(".git/modules/x")).unwrap();
    std::fs::rename(root.join(".git/config"), outside.join("config")).unwrap();
    std::fs::rename(root.join(".git/info/exclude"), outside.join("info/exclude")).unwrap();
    std::fs::remove_dir_all(root.join(".git/info")).unwrap();
    let links = [
        (".git/config", "config"),
        (".git/info", "info"),
        (".git/modules/x/hooks", "hooks"),
    ];
    for (inner, target) in links {
        std::os::unix::fs::symlink(outside.join(target), root.join(inner)).unwrap();
    }
    let (repo, _) = register_with_work(&daemon, &root).await;
    let dest = daemon.tmp.path().join("backup");
    backup(&daemon, &dest, &repo).await;

    let stopped = daemon.stop_keeping().await;
    let mut config = std::fs::read_to_string(outside.join("config")).unwrap();
    config.push_str("# live\n");
    for (inner, _) in links {
        std::fs::remove_file(root.join(inner)).unwrap();
    }
    std::fs::write(root.join(".git/config"), &config).unwrap();
    for dir in [".git/info", ".git/modules/x/hooks"] {
        std::fs::create_dir(root.join(dir)).unwrap();
        std::fs::write(root.join(dir).join("exclude"), "live\n").unwrap();
    }
    std::fs::remove_file(outside.join("config")).unwrap();
    let kept = [".git/config", ".git/info", ".git/modules/x/hooks"].map(|inner| root.join(inner));
    let before = tree(&[&kept[1], &kept[2], &outside]);

    let mut opts = options(&stopped.config, &stopped.config.paths.state_dir);
    opts.force = true;
    let report = run_restore(&dest, opts).await.unwrap();
    assert_eq!(report.warnings.len(), kept.len(), "{:#?}", report.warnings);
    for (live, warning) in kept.iter().zip(&report.warnings) {
        assert!(!live.is_symlink(), "{}", live.display());
        assert!(
            warning.starts_with(&format!("{} is kept as it is", live.display())),
            "{warning}"
        );
    }
    assert_eq!(std::fs::read_to_string(&kept[0]).unwrap(), config);
    assert_unchanged(&before, &tree(&[&kept[1], &kept[2], &outside]));
    git(&root, &["fsck", "--full", "--strict"]);
}

/// A kept `.git/info` is only that directory: `objects/info`, whose
/// `alternates` lists where borrowed objects are, is restored.
#[tokio::test(flavor = "multi_thread")]
async fn a_kept_info_directory_does_not_leave_out_objects_info() {
    let (daemon, root) = colocated().await;
    let donor = daemon.tmp.path().join("donor");
    std::fs::create_dir(&donor).unwrap();
    git(&donor, &["init", "--quiet"]);
    git(
        &donor,
        &[
            "-c",
            "user.name=a",
            "-c",
            "user.email=a@example.com",
            "commit",
            "--quiet",
            "--allow-empty",
            "-m",
            "lent",
        ],
    );
    let lent = git(&donor, &["rev-parse", "HEAD"]);
    let (repo, _) = register_with_work(&daemon, &root).await;
    let alternates = std::fs::canonicalize(&donor).unwrap().join(".git/objects");
    std::fs::write(
        root.join(".git/objects/info/alternates"),
        format!("{}\n", alternates.display()),
    )
    .unwrap();
    git(&root, &["update-ref", "refs/heads/borrowed", &lent]);
    let info = daemon.tmp.path().join("info");
    std::fs::rename(root.join(".git/info"), &info).unwrap();
    std::os::unix::fs::symlink(&info, root.join(".git/info")).unwrap();
    let dest = daemon.tmp.path().join("backup");
    backup(&daemon, &dest, &repo).await;

    let stopped = daemon.stop_keeping().await;
    std::fs::remove_dir_all(root.join(".git")).unwrap();
    git(&root, &["init", "--quiet"]);
    let mut opts = options(&stopped.config, &stopped.config.paths.state_dir);
    opts.force = true;
    let report = run_restore(&dest, opts).await.unwrap();
    assert_eq!(report.warnings.len(), 1, "{:#?}", report.warnings);
    git(&root, &["fsck", "--full", "--strict"]);
}

/// In a repository that is not colocated, `.jj/repo/store/git` follows the
/// rules of a `.git`: its linked `config` restores, and never over a real one.
#[tokio::test(flavor = "multi_thread")]
async fn a_linked_config_in_the_internal_git_store_is_not_data() {
    let (daemon, _) = colocated().await;
    let root = daemon.tmp.path().join("internal");
    std::fs::create_dir(&root).unwrap();
    let at = root.clone();
    tokio::task::spawn_blocking(move || {
        pollster::block_on(Repo::init_internal_git(&at, &test_settings())).unwrap();
    })
    .await
    .unwrap();
    let root = std::fs::canonicalize(&root).unwrap();
    let outside = std::fs::canonicalize(daemon.tmp.path())
        .unwrap()
        .join("outside-config");
    let config = root.join(".jj/repo/store/git/config");
    std::fs::rename(&config, &outside).unwrap();
    std::os::unix::fs::symlink(&outside, &config).unwrap();
    let (repo, commit) = register_with_work(&daemon, &root).await;
    let dest = daemon.tmp.path().join("backup");
    backup(&daemon, &dest, &repo).await;

    let stopped = daemon.stop_keeping().await;
    let mut opts = options(&stopped.config, &stopped.config.paths.state_dir);
    opts.force = true;
    let report = run_restore(&dest, opts.clone()).await.unwrap();
    assert_eq!(std::fs::read_link(&config).unwrap(), outside);
    assert_eq!(report.warnings.len(), 1, "{:#?}", report.warnings);
    assert!(report.warnings[0].contains("does not hold what is there"));
    assert!(has_commit(&root, &commit).await);

    let mut live = std::fs::read_to_string(&outside).unwrap();
    live.push_str("# live\n");
    std::fs::remove_file(&config).unwrap();
    std::fs::write(&config, &live).unwrap();
    let report = run_restore(&dest, opts).await.unwrap();
    assert!(!config.is_symlink());
    assert_eq!(std::fs::read_to_string(&config).unwrap(), live);
    assert_eq!(report.warnings.len(), 1, "{:#?}", report.warnings);
    assert!(report.warnings[0].contains("is kept as it is"));
    assert!(has_commit(&root, &commit).await);
}

/// git's symbolic refs stored as links (`core.preferSymlinkRefs`) restore as
/// they are, although their text leads nowhere as a path.
#[tokio::test(flavor = "multi_thread")]
async fn symbolic_refs_stored_as_links_restore() {
    let (daemon, root) = colocated().await;
    let (repo, commit) = register_with_work(&daemon, &root).await;
    git(&root, &["config", "core.preferSymlinkRefs", "true"]);
    git(&root, &["update-ref", "refs/heads/work", &commit]);
    git(&root, &["update-ref", "refs/remotes/origin/main", &commit]);
    git(&root, &["symbolic-ref", "HEAD", "refs/heads/work"]);
    git(
        &root,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    let loose = daemon.tmp.path().join("loose");
    backup(&daemon, &loose, &repo).await;
    git(&root, &["pack-refs", "--all"]);
    let links = [".git/HEAD", ".git/refs/remotes/origin/HEAD"]
        .map(|inner| (inner, std::fs::read_link(root.join(inner)).unwrap()));
    let packed = daemon.tmp.path().join("packed");
    backup(&daemon, &packed, &repo).await;

    let stopped = daemon.stop_keeping().await;
    git(&root, &["symbolic-ref", "HEAD", "refs/heads/elsewhere"]);
    let new_root = stopped.tmp.path().join("new-root");
    std::fs::create_dir(&new_root).unwrap();
    let mut over_live = options(&stopped.config, &stopped.config.paths.state_dir);
    over_live.force = true;
    let mut into_empty = options(&stopped.config, &stopped.tmp.path().join("new-state"));
    into_empty.root = Some(new_root.clone());
    // jj cannot open a repository whose `HEAD` link names a packed ref, so
    // `--root`, which opens it, restores the backup with the ref loose.
    for (at, src, opts) in [(&root, packed, over_live), (&new_root, loose, into_empty)] {
        let report = run_restore(&src, opts).await.unwrap();
        assert_eq!(report.warnings, Vec::<String>::new());
        for (inner, target) in &links {
            assert_eq!(&std::fs::read_link(at.join(inner)).unwrap(), target);
        }
        // Not `fsck`: git's own fails on a symbolic ref stored as a link.
        git(at, &["rev-parse", "--verify", "HEAD"]);
        git(at, &["rev-parse", "--verify", "refs/remotes/origin/HEAD"]);
    }
}

/// A live `.jj/repo` that is a link to nothing is found before anything
/// changes, and `--force` sets it aside.
#[tokio::test(flavor = "multi_thread")]
async fn a_live_jj_repo_that_is_a_link_to_nothing_is_set_aside_only_by_force() {
    let (daemon, root) = colocated().await;
    let (repo, commit) = register_with_work(&daemon, &root).await;
    let dest = daemon.tmp.path().join("backup");
    backup(&daemon, &dest, &repo).await;

    let stopped = daemon.stop_keeping().await;
    let state_dir = stopped.config.paths.state_dir.clone();
    let jj = root.join(".jj/repo");
    std::fs::rename(&jj, stopped.tmp.path().join("moved-repo")).unwrap();
    std::os::unix::fs::symlink(stopped.tmp.path().join("gone"), &jj).unwrap();
    let before = tree(&[&root, &state_dir]);
    let mut opts = options(&stopped.config, &state_dir);
    let error = run_restore(&dest, opts.clone()).await.unwrap_err();
    assert!(matches!(&error, RestoreError::LivePath { .. }), "{error:?}");
    assert_unchanged(&before, &tree(&[&root, &state_dir]));

    opts.force = true;
    let report = run_restore(&dest, opts).await.unwrap();
    assert!(!jj.is_symlink() && jj.is_dir());
    assert!(report.replaced.iter().any(|path| path.is_symlink()));
    assert!(has_commit(&root, &commit).await);
}

/// Where the backup has a file or a link and the live `.git` a real directory
/// that must be replaced, or the other way round, the restore is refused before
/// anything changes.
#[tokio::test(flavor = "multi_thread")]
async fn a_link_and_a_directory_in_one_place_are_refused_before_anything_changes() {
    let (daemon, root) = colocated().await;
    let (outside, _) = link_what_is_not_data(&daemon, &root);
    let (repo, commit) = register_with_work(&daemon, &root).await;
    std::fs::remove_file(root.join(".git/tool")).unwrap();
    std::fs::create_dir(root.join(".git/tool")).unwrap();
    std::fs::write(root.join(".git/tool/state"), "live\n").unwrap();
    git(&root, &["update-ref", "refs/heads/foo", &commit]);
    let holds_directory = daemon.tmp.path().join("holds-a-directory");
    backup(&daemon, &holds_directory, &repo).await;
    let stopped = daemon.stop_keeping().await;
    let state_dir = stopped.config.paths.state_dir.clone();
    let mut opts = options(&stopped.config, &state_dir);
    opts.force = true;

    let refused = async |named: &str| {
        let before = tree(&[&root, &outside, &state_dir]);
        let error = run_restore(&holds_directory, opts.clone())
            .await
            .unwrap_err();
        let RestoreError::LivePath { source, .. } = &error else {
            panic!("{error:?}");
        };
        assert!(source.to_string().contains(named), "{source}");
        assert_unchanged(&before, &tree(&[&root, &outside, &state_dir]));
    };
    std::fs::remove_dir_all(root.join(".git/tool")).unwrap();
    std::os::unix::fs::symlink(outside.join("module-objects"), root.join(".git/tool")).unwrap();
    refused(".git/tool").await;

    // A branch in the backup, a directory of branches live.
    std::fs::remove_file(root.join(".git/tool")).unwrap();
    git(&root, &["update-ref", "-d", "refs/heads/foo"]);
    git(&root, &["update-ref", "refs/heads/foo/bar", &commit]);
    refused(".git/refs/heads/foo").await;
}

/// A live `.git` that is a link is restored into, and stays a link. One the
/// restore cannot write into is refused before anything changes.
#[tokio::test(flavor = "multi_thread")]
async fn restoring_over_a_linked_git_writes_into_it_or_refuses() {
    let (daemon, root) = colocated().await;
    let moved = link_out(&daemon, &root, ".git", false);
    let (repo, _) = register_with_work(&daemon, &root).await;
    let dest = daemon.tmp.path().join("backup");
    backup(&daemon, &dest, &repo).await;
    let stopped = daemon.stop_keeping().await;
    let state_dir = stopped.config.paths.state_dir.clone();
    let mut opts = options(&stopped.config, &state_dir);
    opts.force = true;

    // Left where the database is staged, a link is not written through.
    let victim = stopped.tmp.path().join("victim");
    std::fs::write(&victim, "keep me\n").unwrap();
    std::os::unix::fs::symlink(&victim, state_dir.join("reef.sqlite3.restore")).unwrap();

    let head = std::fs::read(moved.join("HEAD")).unwrap();
    std::fs::write(moved.join("HEAD"), "ref: refs/heads/elsewhere\n").unwrap();
    run_restore(&dest, opts.clone()).await.unwrap();
    assert_eq!(std::fs::read(&victim).unwrap(), b"keep me\n");
    assert_eq!(std::fs::read(moved.join("HEAD")).unwrap(), head);
    assert_eq!(std::fs::read_link(root.join(".git")).unwrap(), moved);
    git(&root, &["fsck", "--full", "--strict"]);

    // A linked `.git/objects` gets back what it lacks.
    std::fs::rename(moved.join("objects"), stopped.tmp.path().join("objects")).unwrap();
    std::os::unix::fs::symlink(stopped.tmp.path().join("objects"), moved.join("objects")).unwrap();
    let object = walkdir::WalkDir::new(dest.join("repos").join(&repo).join("git/objects"))
        .into_iter()
        .map(Result::unwrap)
        .find(|entry| entry.file_type().is_file())
        .expect("an object in the backup")
        .into_path();
    let inner = object
        .strip_prefix(dest.join("repos").join(&repo).join("git"))
        .unwrap();
    std::fs::remove_file(moved.join(inner)).unwrap();
    run_restore(&dest, opts.clone()).await.unwrap();
    assert!(moved.join(inner).is_file());
    assert!(moved.join("objects").is_symlink());
    git(&root, &["fsck", "--full", "--strict"]);

    // A directory inside `.git` that leads out of it.
    let shared = stopped.tmp.path().join("shared-info");
    std::fs::rename(moved.join("info"), &shared).unwrap();
    std::os::unix::fs::symlink(&shared, moved.join("info")).unwrap();
    let before = tree(&[&root, &moved, &shared, &state_dir]);
    let error = run_restore(&dest, opts.clone()).await.unwrap_err();
    assert!(matches!(&error, RestoreError::LivePath { .. }), "{error:?}");
    assert_unchanged(&before, &tree(&[&root, &moved, &shared, &state_dir]));

    // A link to nothing, and to a file.
    let file = stopped.tmp.path().join("file");
    std::fs::write(&file, "keep me\n").unwrap();
    for target in [stopped.tmp.path().join("gone"), file] {
        std::fs::remove_file(root.join(".git")).unwrap();
        std::os::unix::fs::symlink(&target, root.join(".git")).unwrap();
        let before = tree(&[&root, &moved, &state_dir]);
        let error = run_restore(&dest, opts.clone()).await.unwrap_err();
        assert!(matches!(&error, RestoreError::LivePath { .. }), "{error:?}");
        assert_unchanged(&before, &tree(&[&root, &moved, &state_dir]));
    }
}
