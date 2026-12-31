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

use common::{
    GIT_ONLY, SyntheticRepo, TestBackend, TestDaemon, init_synthetic_repo_on, logs, test_settings,
};
use jj_lib::backend::CommitId;
use jj_lib::repo::Repo as _;
use reef_api::v1::{
    BackupResponse, BackupStep, CreateWorkspaceRequest, IfNotJj, ListWorkspacesRequest, Workspace,
    WorkspaceState, create_workspace_request,
};
use reef_daemon::client::ClientError;
use reef_daemon::client::json::millis_of;
use reef_daemon::config::Config;
use reef_daemon::db::META_REMATERIALIZE_PENDING;
use reef_daemon::error::Advise as _;
use reef_daemon::maintenance::backup::{HEADS_FILE, MANIFEST_FILE, Manifest, read_op_heads};
use reef_daemon::maintenance::restore::{RestoreError, RestoreOptions, RestoreReport, restore};
use reef_daemon::model::{RepoId, Timestamp};
use reef_daemon::testing::{on_backup_copy, unmount_under};
use reef_lib::error::{Classify as _, ErrorChain, ErrorKind};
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

    // Where git's fsmonitor keeps its socket (#746).
    let socket = root.join(".git/fsmonitor--daemon.ipc");
    let _monitor = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let dest = daemon.tmp.path().join("backup");
    let (_, manifest) = backup(&daemon, &dest, &repo).await;
    assert!(manifest.repos[0].colocated);
    assert!(
        !dest
            .join("repos")
            .join(&repo)
            .join("git/fsmonitor--daemon.ipc")
            .exists()
    );
    let git = dest.join("repos").join(&repo).join("git");
    assert!(git.join("objects").is_dir(), ".git/objects was copied");
    assert!(git.join("HEAD").is_file());
    assert!(!git.join("index").exists(), "git's index is left out");
    let stopped = daemon.stop_keeping().await;
    let state_dir = stopped.config.paths.state_dir.clone();

    // `--force` writes over a colocated repository's `.git`, so the hint says so (#746), and
    // where what its refs named is kept (#757).
    let heads_type = root.join(".jj/repo/op_heads/type");
    let kept = std::fs::read(&heads_type).unwrap();
    Damage::HeadsType.apply(&root);
    let into = daemon_root(&state_dir);
    let error = run_restore(&dest, options(&stopped.config, &into))
        .await
        .unwrap_err();
    let hint = error.advice().expect("advice").hint;
    assert!(hint.contains("refs/reef/replaced/"), "{hint}");
    std::fs::write(&heads_type, kept).unwrap();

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

/// #746: a repository whose git objects are gone, colocated or its own, is not listed as
/// backed up.
#[tokio::test(flavor = "multi_thread")]
async fn a_repository_without_its_git_objects_is_missing() {
    GIT_ONLY.announce();
    let (daemon, internal) = fixture_on(GIT_ONLY).await;
    remove(&internal.root.join(".jj/repo/store/git"));
    let root = daemon.tmp.path().join("colocated");
    std::fs::create_dir(&root).unwrap();
    let at = root.clone();
    tokio::task::spawn_blocking(move || {
        pollster::block_on(Repo::init_colocated_git(&at, &test_settings())).unwrap();
    })
    .await
    .unwrap();
    daemon
        .client
        .register_repository(&root, IfNotJj::Fail)
        .await
        .unwrap();
    remove(&root.join(".git"));

    let dest = daemon.tmp.path().join("backup");
    let error = backup_error(&daemon, &dest).await;
    assert_eq!(error.reason(), "BACKUP_PARTIAL", "{error:?}");
    let manifest = Manifest::read(&dest).unwrap();
    assert!(manifest.repos.is_empty(), "{manifest:?}");
    let why: Vec<&str> = manifest
        .missing
        .iter()
        .map(|repo| repo.error.as_str())
        .collect();
    assert!(why[0].contains(".jj/repo/store/git/objects"), "{why:?}");
    assert!(why[1].contains("colocated/.git/objects"), "{why:?}");
}

/// The files directly in `dir`.
fn files_in(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect()
}

/// #746: a repository is listed as backed up only if its copy holds what a restore opens. Each
/// case damages one, beside a good one.
#[tokio::test(flavor = "multi_thread")]
async fn a_repository_whose_copy_would_not_restore_is_missing() {
    type Case = (&'static str, fn(&Path), &'static str);
    let cases: [Case; 6] = [
        (
            "no head",
            |root| {
                for head in files_in(&root.join(".jj/repo/op_heads/heads")) {
                    std::fs::remove_file(head).unwrap();
                }
            },
            ".jj/repo/op_heads: no operation head",
        ),
        (
            "an empty head operation",
            |root| {
                for head in live_heads(root) {
                    let operation = root.join(".jj/repo/op_store/operations").join(head);
                    std::fs::remove_file(&operation).unwrap();
                    std::fs::write(&operation, "").unwrap();
                }
            },
            ".jj/repo/op_store/operations/",
        ),
        (
            "no operations",
            |root| remove(&root.join(".jj/repo/op_store/operations")),
            ".jj/repo/op_store/operations/",
        ),
        (
            "no views",
            |root| remove(&root.join(".jj/repo/op_store/views")),
            ".jj/repo/op_store/views/",
        ),
        (
            "no git_target",
            |root| std::fs::remove_file(root.join(".jj/repo/store/git_target")).unwrap(),
            ".jj/repo/store/git_target",
        ),
        (
            "no colocated objects",
            |root| remove(&root.join(".git/objects")),
            ".git/objects",
        ),
    ];
    GIT_ONLY.announce();
    let (daemon, good) = fixture_on(GIT_ONLY).await;
    let mut damaged = Vec::new();
    for (name, damage, named) in cases {
        let root = daemon.tmp.path().join(name.replace(' ', "-"));
        let at = root.clone();
        let colocated = name == "no colocated objects";
        tokio::task::spawn_blocking(move || {
            if colocated {
                std::fs::create_dir(&at).unwrap();
                pollster::block_on(Repo::init_colocated_git(&at, &test_settings())).unwrap();
            } else {
                init_synthetic_repo_on(&at, Preset::Small, GIT_ONLY);
            }
        })
        .await
        .unwrap();
        let registered = daemon
            .client
            .register_repository(&root, IfNotJj::Fail)
            .await
            .unwrap();
        let id = registered.repository.unwrap().id;
        damaged.push((
            name,
            damage,
            named,
            id,
            std::fs::canonicalize(&root).unwrap(),
        ));
    }
    for (_, damage, _, _, root) in &damaged {
        damage(root);
    }

    let dest = daemon.tmp.path().join("backup");
    let error = backup_error(&daemon, &dest).await;
    assert_eq!(error.reason(), "BACKUP_PARTIAL", "{error:?}");
    let manifest = Manifest::read(&dest).unwrap();
    let listed: Vec<&str> = manifest.repos.iter().map(|repo| repo.id.as_str()).collect();
    assert_eq!(listed, [good.id.as_str()], "{:?}", manifest.missing);
    for (name, _, named, id, root) in &damaged {
        let why = manifest.missing.iter().find(|repo| &repo.id == id);
        let Some(why) = why.map(|repo| repo.error.as_str()) else {
            panic!("{name} is not missing: {:?}", manifest.missing);
        };
        let named = format!("{}/{named}", root.display());
        assert!(why.contains(&named), "{name}: {why}");
        assert!(!dest.join("repos").join(id).exists(), "{name}");
    }
}

/// #746: a destination moved away during the copy, with or without another directory left at
/// its path, fails the whole backup, and nothing is made there again.
#[tokio::test(flavor = "multi_thread")]
async fn a_destination_moved_during_the_copy_is_not_sealed() {
    for backend in TestBackend::ALL {
        backend.announce();
        for replaced in [false, true] {
            let (daemon, repos) = three_repos(backend).await;
            let dest = daemon.tmp.path().join("backup");
            let second = daemon
                .handle
                .state()
                .repos
                .get(repos[1].id.parse::<RepoId>().unwrap())
                .unwrap();
            let held = second.pause(Duration::from_secs(60)).await.unwrap();
            let mut stream = daemon.client.backup(&dest, "").await.unwrap();
            loop {
                let step = stream.message().await.unwrap().expect("progress");
                if step.step() == BackupStep::Artifacts && step.repo_id == repos[1].id {
                    break;
                }
            }
            let moved = daemon.tmp.path().join("moved");
            std::fs::rename(&dest, &moved).unwrap();
            if replaced {
                std::fs::create_dir(&dest).unwrap();
            }
            drop(held);
            let error = loop {
                match stream.message().await {
                    Ok(Some(step)) => assert_ne!(step.step(), BackupStep::Done),
                    Ok(None) => panic!("the backup ended without a result"),
                    Err(status) => break ClientError::from(status),
                }
            };
            assert_eq!(error.reason(), "", "{error:?}");
            let message = error.to_string();
            assert!(message.contains("no longer the directory"), "{message}");
            assert_eq!(manifest_json(&moved)["complete"], false);
            if replaced {
                assert!(!dest.join(MANIFEST_FILE).exists());
            } else {
                assert!(!dest.exists(), "made again: {error}");
            }
        }
    }
}

/// #743: a parent of the destination that may be entered and written to but not read cannot be
/// opened to sync it, and the backup goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_destination_under_an_unreadable_parent_is_backed_up() {
    use std::os::unix::fs::PermissionsExt as _;
    GIT_ONLY.announce();
    let (daemon, _repo) = fixture_on(GIT_ONLY).await;
    let mode = |path: &Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    // One there already, and one the backup makes.
    for (parent_mode, existing) in [(0o311, true), (0o333, false)] {
        let parent = daemon.tmp.path().join(format!("parent-{parent_mode:o}"));
        let dest = parent.join("backup");
        std::fs::create_dir(&parent).unwrap();
        if existing {
            std::fs::create_dir(&dest).unwrap();
        }
        mode(&parent, parent_mode);
        let (_, manifest) = backup(&daemon, &dest, "").await;
        mode(&parent, 0o700);
        assert!(manifest.complete);
    }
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

/// Three registered repositories, in registration order.
async fn three_repos(backend: TestBackend) -> (TestDaemon, Vec<SyntheticRepo>) {
    let (daemon, first) = fixture_on(backend).await;
    let mut repos = vec![first];
    for name in ["second", "third"] {
        let root = daemon.tmp.path().join(name);
        let at = root.clone();
        tokio::task::spawn_blocking(move || init_synthetic_repo_on(&at, Preset::Small, backend))
            .await
            .unwrap();
        let registered = daemon
            .client
            .register_repository(&root, IfNotJj::Fail)
            .await
            .unwrap();
        repos.push(SyntheticRepo {
            root: std::fs::canonicalize(&root).unwrap(),
            id: registered.repository.unwrap().id,
        });
    }
    (daemon, repos)
}

/// The error a backup of every repository into `dest` ends with.
async fn backup_error(daemon: &TestDaemon, dest: &Path) -> ClientError {
    let mut stream = daemon.client.backup(dest, "").await.unwrap();
    loop {
        match stream.message().await {
            Ok(Some(step)) => assert_ne!(step.step(), BackupStep::Done, "the backup succeeded"),
            Ok(None) => panic!("the backup ended without a result"),
            Err(status) => return ClientError::from(status),
        }
    }
}

fn manifest_json(dest: &Path) -> serde_json::Value {
    serde_json::from_str(&std::fs::read_to_string(dest.join(MANIFEST_FILE)).unwrap()).unwrap()
}

/// How a test damages a repository.
#[derive(Clone, Copy, Debug)]
enum Damage {
    /// `op_heads/type` names no store jj has.
    HeadsType,
    /// `op_heads/` is gone.
    HeadsGone,
}

impl Damage {
    fn apply(self, root: &Path) {
        let op_heads = root.join(".jj/repo/op_heads");
        match self {
            Self::HeadsType => std::fs::write(op_heads.join("type"), "damaged").unwrap(),
            Self::HeadsGone => std::fs::remove_dir_all(&op_heads).unwrap(),
        }
    }
}

/// #746: one repository the backup cannot read is named and left out, and the others restore.
#[tokio::test(flavor = "multi_thread")]
async fn a_damaged_repository_does_not_stop_the_others() {
    for backend in TestBackend::ALL {
        backend.announce();
        for damage in [Damage::HeadsType, Damage::HeadsGone] {
            let (daemon, repos) = three_repos(backend).await;
            damage.apply(&repos[1].root);
            let dest = daemon.tmp.path().join("backup");

            let error = backup_error(&daemon, &dest).await;
            assert_eq!(error.reason(), "BACKUP_PARTIAL", "{damage:?}: {error:?}");
            let message = error.to_string();
            assert!(message.contains("not copied: 1;"), "{message}");
            assert!(message.contains(MANIFEST_FILE), "{message}");
            assert_eq!(
                error.metadata()["manifest_path"],
                dest.join(MANIFEST_FILE).display().to_string()
            );

            let manifest = manifest_json(&dest);
            assert_eq!(manifest["complete"], true);
            // What keeps a reef without `missing` from restoring it as a full one.
            assert_eq!(manifest["version"], 2);
            let ids = |key: &str| -> Vec<String> {
                manifest[key]
                    .as_array()
                    .unwrap_or_else(|| panic!("no {key}: {manifest}"))
                    .iter()
                    .map(|repo| repo["id"].as_str().unwrap().to_owned())
                    .collect()
            };
            assert_eq!(ids("repos"), [repos[0].id.clone(), repos[2].id.clone()]);
            assert_eq!(ids("missing"), [repos[1].id.clone()]);
            let why = manifest["missing"][0]["error"].as_str().unwrap();
            assert!(why.contains("op_heads"), "{why}");
            assert!(
                !dest.join("repos").join(&repos[1].id).exists(),
                "no partial copy is left behind"
            );

            let good: Vec<Vec<String>> = [&repos[0], &repos[2]]
                .iter()
                .map(|repo| live_heads(&repo.root))
                .collect();
            let stopped = daemon.stop_keeping().await;
            let state_dir = stopped.config.paths.state_dir.clone();
            remove(&repos[0].root.join(".jj/repo"));
            remove(&repos[2].root.join(".jj/repo"));
            let mut opts = options(&stopped.config, &state_dir);
            opts.force = true;
            let report = run_restore(&dest, opts.clone()).await.unwrap();
            assert_eq!(report.repos.len(), 2, "{report:?}");
            assert_eq!(report.missing.len(), 1, "{report:?}");
            assert_eq!(report.missing[0].id, repos[1].id);

            opts.repo = Some(repos[1].id.parse().unwrap());
            let refused = run_restore(&dest, opts.clone()).await.unwrap_err();
            assert!(
                matches!(&refused, RestoreError::NotBackedUp(repo) if repo.id == repos[1].id),
                "{refused:?}"
            );
            opts.repo = None;
            opts.root = Some(daemon_root(&state_dir));
            let refused = run_restore(&dest, opts).await.unwrap_err();
            assert!(
                matches!(refused, RestoreError::RootNeedsRepo(3)),
                "{refused:?}"
            );
            assert_eq!(live_heads(&repos[0].root), good[0]);
            assert_eq!(live_heads(&repos[2].root), good[1]);
        }
    }
}

/// A directory beside the state directory, never created.
fn daemon_root(state_dir: &Path) -> PathBuf {
    state_dir.with_file_name("another-root")
}

/// #746: a repository whose store type is damaged is not listed as backed up, since what holds
/// its objects cannot be told.
#[tokio::test(flavor = "multi_thread")]
async fn a_repository_of_unknown_store_type_is_missing() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        std::fs::write(repo.root.join(".jj/repo/store/type"), "damaged").unwrap();
        // A daemon that already has the repository open knows what it is.
        let daemon = daemon.restart().await;
        let dest = daemon.tmp.path().join("backup");

        let error = backup_error(&daemon, &dest).await;
        assert_eq!(error.reason(), "BACKUP_PARTIAL", "{error:?}");
        let manifest = Manifest::read(&dest).unwrap();
        assert!(manifest.repos.is_empty(), "{manifest:?}");
        let why = &manifest.missing[0].error;
        assert!(why.contains("store/type"), "{why}");
    }
}

/// #746: a destination that stops taking writes fails the whole backup; it is not a
/// repository left out.
#[tokio::test(flavor = "multi_thread")]
async fn a_destination_failure_stops_the_backup() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repos) = three_repos(backend).await;
        let dest = daemon.tmp.path().join("backup");
        // The backup waits for the second repository's thread, so the destination is broken
        // between the first repository and the third.
        let second = daemon
            .handle
            .state()
            .repos
            .get(repos[1].id.parse::<RepoId>().unwrap())
            .unwrap();
        let held = second.pause(Duration::from_secs(60)).await.unwrap();
        let mut stream = daemon.client.backup(&dest, "").await.unwrap();
        loop {
            let step = stream.message().await.unwrap().expect("progress");
            if step.step() == BackupStep::Artifacts && step.repo_id == repos[1].id {
                break;
            }
        }
        std::fs::write(dest.join("repos").join(&repos[2].id), "in the way").unwrap();
        drop(held);
        let error = loop {
            match stream.message().await {
                Ok(Some(step)) => assert_ne!(step.step(), BackupStep::Done),
                Ok(None) => panic!("the backup ended without a result"),
                Err(status) => break ClientError::from(status),
            }
        };
        assert_eq!(error.reason(), "", "{error:?}");
        assert!(error.to_string().contains(&repos[2].id), "{error}");
        assert_eq!(manifest_json(&dest)["complete"], false);
        let into = daemon.tmp.path().join("restored");
        let refused = run_restore(&dest, options(&daemon.config, &into))
            .await
            .unwrap_err();
        assert!(
            matches!(refused, RestoreError::Incomplete(_)),
            "{refused:?}"
        );
    }
}

/// #746: a backup taken before manifests listed missing repositories restores.
#[tokio::test(flavor = "multi_thread")]
async fn a_backup_without_a_missing_list_restores() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, _repo) = fixture_on(backend).await;
        // Parents the backup creates, which it syncs (#743).
        let dest = daemon.tmp.path().join("new/parents/backup");
        backup(&daemon, &dest, "").await;
        let mut manifest = manifest_json(&dest);
        assert_eq!(manifest["version"], 1, "a full backup");
        manifest.as_object_mut().unwrap().remove("missing");
        std::fs::write(dest.join(MANIFEST_FILE), manifest.to_string()).unwrap();
        let into = daemon.tmp.path().join("restored");
        let root = daemon.tmp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let mut opts = options(&daemon.config, &into);
        opts.root = Some(root);
        let report = run_restore(&dest, opts.clone()).await.unwrap();
        assert_eq!(report.repos.len(), 1, "{report:?}");

        manifest["version"] = 3.into();
        std::fs::write(dest.join(MANIFEST_FILE), manifest.to_string()).unwrap();
        let refused = run_restore(&dest, opts).await.unwrap_err();
        let message = refused.to_string();
        assert!(message.contains("reads formats 1 and 2"), "{message}");
    }
}

/// #746: restoring over a repository whose heads cannot be read names the file and asks for
/// `--force`.
#[tokio::test(flavor = "multi_thread")]
async fn restore_over_unreadable_heads_names_the_file() {
    for backend in TestBackend::ALL {
        backend.announce();
        for (damage, file) in [
            (Damage::HeadsType, "op_heads/type"),
            (Damage::HeadsGone, "op_heads/type"),
        ] {
            let (daemon, repo) = fixture_on(backend).await;
            let dest = daemon.tmp.path().join("backup");
            backup(&daemon, &dest, "").await;
            let heads = live_heads(&repo.root);
            let stopped = daemon.stop_keeping().await;
            let state_dir = stopped.config.paths.state_dir.clone();
            damage.apply(&repo.root);
            remove(&state_dir.join("reef.sqlite3"));

            let error = run_restore(&dest, options(&stopped.config, &state_dir))
                .await
                .unwrap_err();
            let message = ErrorChain(&error).to_string();
            let named = repo.root.join(".jj/repo").join(file);
            assert!(message.contains(&named.display().to_string()), "{message}");
            let hint = error.advice().expect("advice").hint;
            assert!(hint.contains("--force"), "{hint}");

            let mut opts = options(&stopped.config, &state_dir);
            opts.force = true;
            run_restore(&dest, opts).await.unwrap();
            assert_eq!(live_heads(&repo.root), heads);
        }
    }
}

/// Registers the repository `make` creates at `<tmp>/<name>`.
async fn register(
    daemon: &TestDaemon,
    name: &str,
    make: impl FnOnce(&Path) + Send + 'static,
) -> SyntheticRepo {
    let root = daemon.tmp.path().join(name);
    let at = root.clone();
    tokio::task::spawn_blocking(move || make(&at))
        .await
        .unwrap();
    let registered = daemon
        .client
        .register_repository(&root, IfNotJj::Fail)
        .await
        .unwrap();
    SyntheticRepo {
        root: std::fs::canonicalize(&root).unwrap(),
        id: registered.repository.unwrap().id,
    }
}

/// A colocated repository with one committed file.
fn init_colocated(root: &Path) {
    std::fs::create_dir(root).unwrap();
    let mut repo = pollster::block_on(Repo::init_colocated_git(root, &test_settings())).unwrap();
    std::fs::write(root.join("a.txt"), "a\n").unwrap();
    pollster::block_on(repo.snapshot("snapshot")).unwrap();
}

/// A repository with its own git store, under `.jj/repo`.
fn init_internal(root: &Path) {
    init_synthetic_repo_on(root, Preset::Small, GIT_ONLY);
}

/// Runs `change` once, before the backup copies the `nth` file at or under `under`. The flag
/// says it ran.
fn change_during_copy(
    under: PathBuf,
    nth: usize,
    change: impl FnOnce() + Send + 'static,
) -> Arc<AtomicBool> {
    let ran = Arc::new(AtomicBool::new(false));
    let (flag, mut seen, mut change) = (ran.clone(), 0, Some(change));
    on_backup_copy(move |path| {
        if path.starts_with(&under) {
            seen += 1;
            if seen == nth
                && let Some(change) = change.take()
            {
                change();
                flag.store(true, Ordering::SeqCst);
            }
        }
    });
    ran
}

/// Why `manifest` has no copy of repository `id`; panics if it lists it.
fn why_missing<'a>(manifest: &'a Manifest, id: &str) -> &'a str {
    assert!(manifest.repo(id).is_none(), "{id} is listed");
    let entry = manifest.missing.iter().find(|repo| repo.id == id);
    &entry
        .unwrap_or_else(|| panic!("{id} is not missing: {manifest:?}"))
        .error
}

/// #746: a repository that goes away during its copy is not listed as backed up, however far
/// the copy got: moved, replaced by an empty one, or with only one of its two directories gone.
#[tokio::test(flavor = "multi_thread")]
async fn a_repository_moved_during_its_copy_is_missing() {
    GIT_ONLY.announce();
    // What moves away, and the empty directories then made where the repository was.
    let cases: [(&str, &[&str]); 4] = [
        ("", &[]),
        ("", &[".jj/repo", ".git"]),
        (".git", &[".git"]),
        (".jj/repo", &[".jj/repo"]),
    ];
    for (moved, made) in cases {
        let (daemon, good) = fixture_on(GIT_ONLY).await;
        let repo = register(&daemon, "moving", init_colocated).await;
        let (root, away) = (repo.root.clone(), daemon.tmp.path().join("away"));
        let ran = change_during_copy(root.join(".git/objects"), 2, {
            let root = root.clone();
            move || {
                let gone = if moved.is_empty() {
                    root.clone()
                } else {
                    root.join(moved)
                };
                std::fs::rename(gone, away).unwrap();
                for directory in made {
                    std::fs::create_dir_all(root.join(directory)).unwrap();
                }
            }
        });

        let dest = daemon.tmp.path().join("backup");
        let error = backup_error(&daemon, &dest).await;
        assert!(ran.load(Ordering::SeqCst));
        assert_eq!(
            error.reason(),
            "BACKUP_PARTIAL",
            "{moved:?} {made:?}: {error:?}"
        );
        let manifest = Manifest::read(&dest).unwrap();
        let why = why_missing(&manifest, &repo.id);
        assert!(
            why.contains("moved, replaced or removed"),
            "{moved:?} {made:?}: {why}"
        );
        assert!(manifest.repo(&good.id).is_some(), "{manifest:?}");
        assert!(!dest.join("repos").join(&repo.id).exists());
    }
}

/// `jj git colocation enable` or `disable` on `root`: with the `jj` CLI, or without one by
/// hand, as it moves the git directory.
#[allow(clippy::print_stderr, reason = "says which of the two ran")]
fn set_colocation(root: &Path, colocate: bool) {
    let run = |program: &str, args: &[&str]| {
        std::process::Command::new(program)
            .args(args)
            .current_dir(root)
            .env("JJ_CONFIG", "/dev/null")
            .env("JJ_USER", "Reef Test")
            .env("JJ_EMAIL", "reef-test@example.com")
            .output()
    };
    let verb = if colocate { "enable" } else { "disable" };
    let version = run("jj", &["--version"]).map(|output| output.stdout);
    if version
        .is_ok_and(|version| version.starts_with(b"jj 0.47.") || version.starts_with(b"jj 0.46."))
    {
        let output = run("jj", &["git", "colocation", verb]).unwrap();
        assert!(output.status.success(), "{output:?}");
        return;
    }
    eprintln!("no supported jj on PATH: colocation {verb} by hand");
    let (store, dot_git) = (root.join(".jj/repo/store"), root.join(".git"));
    let (from, to, target) = if colocate {
        (store.join("git"), dot_git.clone(), "../../../.git")
    } else {
        (dot_git.clone(), store.join("git"), "git")
    };
    std::fs::rename(&from, &to).unwrap();
    std::fs::write(store.join("git_target"), target).unwrap();
    let bare = if colocate { "false" } else { "true" };
    let git_dir = to.to_str().unwrap();
    let output = run("git", &["--git-dir", git_dir, "config", "core.bare", bare]).unwrap();
    assert!(output.status.success(), "{output:?}");
}

fn git_fsck(git_dir: &Path) {
    let output = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .args(["fsck", "--full"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

/// #746: the backup copies the git directory the repository uses now, not the one it used when
/// it was registered, and the restore puts it back there.
#[tokio::test(flavor = "multi_thread")]
async fn a_repository_whose_colocation_changed_is_backed_up_and_restored() {
    GIT_ONLY.announce();
    for enable in [true, false] {
        let (daemon, _) = fixture_on(GIT_ONLY).await;
        let make: fn(&Path) = if enable {
            init_internal
        } else {
            init_colocated
        };
        let repo = register(&daemon, "changed", make).await;
        let at = repo.root.clone();
        tokio::task::spawn_blocking(move || set_colocation(&at, enable))
            .await
            .unwrap();
        let daemon = daemon.restart().await;
        daemon.handle.state().manager.scheduler().pause_watcher();
        let ws = create(&daemon, &repo.id, None).await;
        write(&ws, "b.txt", "b\n");
        let (commit, _) = snapshot(&daemon, &repo.id, &ws).await;

        let dest = daemon.tmp.path().join("backup");
        let (_, manifest) = backup(&daemon, &dest, &repo.id).await;
        let stopped = daemon.stop_keeping().await;
        let state_dir = stopped.config.paths.state_dir.clone();
        let (dot_git, store_git) = (repo.root.join(".git"), repo.root.join(".jj/repo/store/git"));
        let (used, unused) = if enable {
            (&dot_git, &store_git)
        } else {
            (&store_git, &dot_git)
        };
        remove(used);
        remove(&repo.root.join(".jj/repo"));
        remove(&state_dir.join("repos"));
        let mut opts = options(&stopped.config, &state_dir);
        opts.force = true;
        run_restore(&dest, opts).await.unwrap();

        git_fsck(used);
        assert!(!unused.exists(), "enable = {enable}");
        assert_eq!(
            file_at(&repo.root, &commit, "b.txt").await.as_deref(),
            Some("b\n")
        );
        assert_eq!(manifest.repo(&repo.id).unwrap().colocated, enable);
    }
}

/// #746: a colocation that changes while the repository is copied leaves it out.
#[tokio::test(flavor = "multi_thread")]
async fn a_git_target_that_changes_during_the_copy_is_missing() {
    GIT_ONLY.announce();
    let (daemon, _) = fixture_on(GIT_ONLY).await;
    let repo = register(&daemon, "changing", init_colocated).await;
    let target = repo.root.join(".jj/repo/store/git_target");
    let at = target.clone();
    let ran = change_during_copy(target, 1, move || std::fs::write(&at, "git").unwrap());

    let dest = daemon.tmp.path().join("backup");
    let error = backup_error(&daemon, &dest).await;
    assert!(ran.load(Ordering::SeqCst));
    assert_eq!(error.reason(), "BACKUP_PARTIAL", "{error:?}");
    let manifest = Manifest::read(&dest).unwrap();
    let why = why_missing(&manifest, &repo.id);
    assert!(why.contains("store/git_target: changed"), "{why}");
}

/// The repository's `left_out` in `manifest.json`.
fn left_out(dest: &Path, id: &str) -> Vec<String> {
    let manifest = manifest_json(dest);
    let repos = manifest["repos"].as_array().unwrap();
    let repo = repos.iter().find(|repo| repo["id"] == id).unwrap();
    repo["left_out"]
        .as_array()
        .unwrap_or_else(|| panic!("no left_out: {repo}"))
        .iter()
        .map(|path| path.as_str().unwrap().to_owned())
        .collect()
}

/// #746: git data outside a repository is not copied, and the backup and the restore say which.
#[tokio::test(flavor = "multi_thread")]
async fn git_data_outside_a_repository_is_named() {
    GIT_ONLY.announce();
    let (daemon, good) = fixture_on(GIT_ONLY).await;
    let tmp = std::fs::canonicalize(daemon.tmp.path()).unwrap();

    // As `jj git init --git-repo` leaves one.
    let elsewhere = tmp.join("elsewhere.git");
    let at = elsewhere.clone();
    let outside = register(&daemon, "outside", move |root| {
        init_internal(root);
        std::fs::rename(root.join(".jj/repo/store/git"), &at).unwrap();
        let target = at.to_str().unwrap();
        std::fs::write(root.join(".jj/repo/store/git_target"), target).unwrap();
    })
    .await;

    // As a clone with `--shared` leaves one, whose lender borrows in turn.
    let (lender, second) = (tmp.join("lender/objects"), tmp.join("second/objects"));
    std::fs::create_dir_all(lender.join("info")).unwrap();
    std::fs::create_dir_all(&second).unwrap();
    std::fs::write(lender.join("info/alternates"), "../../second/objects\n").unwrap();
    let listed = format!("# borrowed\n{}\n", lender.display());
    let borrower = register(&daemon, "borrower", move |root| {
        init_internal(root);
        let info = root.join(".jj/repo/store/git/objects/info");
        std::fs::create_dir_all(&info).unwrap();
        std::fs::write(info.join("alternates"), listed).unwrap();
    })
    .await;

    let dest = daemon.tmp.path().join("backup");
    backup(&daemon, &dest, "").await;
    assert_eq!(manifest_json(&dest)["version"], 1);
    assert_eq!(left_out(&dest, &good.id), [""; 0]);
    assert_eq!(
        left_out(&dest, &outside.id),
        [elsewhere.display().to_string()]
    );
    assert_eq!(
        left_out(&dest, &borrower.id),
        [lender.display().to_string(), second.display().to_string()]
    );

    remove(&elsewhere.join("objects"));
    let next = daemon.tmp.path().join("next");
    let error = backup_error(&daemon, &next).await;
    assert_eq!(error.reason(), "BACKUP_PARTIAL", "{error:?}");
    let manifest = Manifest::read(&next).unwrap();
    let why = why_missing(&manifest, &outside.id);
    assert!(why.contains("elsewhere.git/objects"), "{why}");

    let stopped = daemon.stop_keeping().await;
    let into = daemon_root(&stopped.config.paths.state_dir);
    let report = run_restore(&dest, options(&stopped.config, &into))
        .await
        .unwrap();
    let named: Vec<(String, PathBuf)> = report
        .left_out
        .iter()
        .map(|(id, path)| (id.as_hex(), path.clone()))
        .collect();
    assert_eq!(
        named,
        [
            (outside.id.clone(), elsewhere),
            (borrower.id.clone(), lender),
            (borrower.id, second),
        ]
    );
}

/// #746: a directory or a file that `objects` only links to is not in the copy, unless the
/// copy holds what the link names.
#[tokio::test(flavor = "multi_thread")]
async fn a_link_out_of_the_copy_in_git_objects_is_missing() {
    use std::os::unix::fs::symlink;

    fn link_pack(objects: &Path, to: &Path, target: &Path) {
        let pack = objects.join("pack");
        std::fs::create_dir_all(&pack).unwrap();
        std::fs::rename(&pack, to).unwrap();
        symlink(target, &pack).unwrap();
    }

    GIT_ONLY.announce();
    let (daemon, _) = fixture_on(GIT_ONLY).await;
    let tmp = daemon.tmp.path().to_owned();
    let linked_directory = register(&daemon, "linked-directory", init_colocated).await;
    let linked_file = register(&daemon, "linked-file", init_internal).await;
    let linked_within = register(&daemon, "linked-within", init_internal).await;

    let away = tmp.join("away-packs");
    link_pack(&linked_directory.root.join(".git/objects"), &away, &away);
    let objects = linked_file.root.join(".jj/repo/store/git/objects");
    let object = files_in(&objects)
        .into_iter()
        .find_map(|entry| files_in(&entry).into_iter().next())
        .expect("a loose object");
    let away = tmp.join("away-object");
    std::fs::rename(&object, &away).unwrap();
    symlink(&away, &object).unwrap();
    let store = linked_within.root.join(".jj/repo/store/git");
    link_pack(
        &store.join("objects"),
        &store.join("held-packs"),
        Path::new("../held-packs"),
    );

    let dest = tmp.join("backup");
    let error = backup_error(&daemon, &dest).await;
    assert_eq!(error.reason(), "BACKUP_PARTIAL", "{error:?}");
    let manifest = Manifest::read(&dest).unwrap();
    let why = why_missing(&manifest, &linked_directory.id);
    assert!(why.contains(".git/objects/pack: a link"), "{why}");
    let why = why_missing(&manifest, &linked_file.id);
    assert!(why.contains(".jj/repo/store/git/objects/"), "{why}");
    assert!(manifest.repo(&linked_within.id).is_some(), "{manifest:?}");
}

/// #746: every `type` file jj reads to open a repository is read from the copy, also while the
/// daemon has the repository open.
#[tokio::test(flavor = "multi_thread")]
async fn a_repository_whose_type_files_would_not_load_is_missing() {
    let cases: [(&str, Option<&str>); 6] = [
        ("store/type", Some("damaged")),
        ("op_store/type", Some("damaged")),
        ("index/type", Some("damaged")),
        ("index/type", None),
        ("submodule_store/type", Some("damaged")),
        ("submodule_store/type", None),
    ];
    GIT_ONLY.announce();
    let (daemon, good) = fixture_on(GIT_ONLY).await;
    let mut damaged = Vec::new();
    for (number, (file, content)) in cases.into_iter().enumerate() {
        let repo = register(&daemon, &format!("typed-{number}"), init_internal).await;
        damaged.push((file, content, repo));
    }
    for (file, content, repo) in &damaged {
        let path = repo.root.join(".jj/repo").join(file);
        match content {
            Some(content) => std::fs::write(path, content).unwrap(),
            None => std::fs::remove_file(path).unwrap(),
        }
    }

    let dest = daemon.tmp.path().join("backup");
    let error = backup_error(&daemon, &dest).await;
    assert_eq!(error.reason(), "BACKUP_PARTIAL", "{error:?}");
    let manifest = Manifest::read(&dest).unwrap();
    assert!(manifest.repo(&good.id).is_some(), "{manifest:?}");
    for (file, content, repo) in &damaged {
        let why = why_missing(&manifest, &repo.id);
        assert!(why.contains(file), "{file} {content:?}: {why}");
    }
}

/// #746: a copy that cannot be read back is the backup's failure, not the repository's.
#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_copy_fails_the_backup() {
    use std::os::unix::fs::PermissionsExt as _;

    // Root reads every file whatever its mode.
    if nix::unistd::geteuid().is_root() {
        return;
    }
    GIT_ONLY.announce();
    let (daemon, repo) = fixture_on(GIT_ONLY).await;
    let head = format!("op_store/operations/{}", live_heads(&repo.root)[0]);
    let files = [&head, "op_store/type", "index/type", "store/git_target"];
    for (number, file) in files.into_iter().enumerate() {
        let dest = daemon.tmp.path().join(format!("backup-{number}"));
        let copy = dest.join("repos").join(&repo.id).join("repo").join(file);
        let at = copy.clone();
        let objects = repo.root.join(".jj/repo/store/git/objects");
        let ran = change_during_copy(objects, 1, move || {
            std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o000)).unwrap();
        });

        let error = backup_error(&daemon, &dest).await;
        assert!(ran.load(Ordering::SeqCst));
        assert_eq!(error.reason(), "", "{file}: {error:?}");
        assert!(error.to_string().contains(file), "{file}: {error}");
        assert_eq!(manifest_json(&dest)["complete"], false, "{file}");
    }
}

/// #746: the root operation has no file, so a repository at it is whole without one.
#[tokio::test(flavor = "multi_thread")]
async fn a_repository_at_the_root_operation_is_backed_up() {
    GIT_ONLY.announce();
    let (daemon, repo) = fixture_on(GIT_ONLY).await;
    let heads = repo.root.join(".jj/repo/op_heads/heads");
    for head in files_in(&heads) {
        std::fs::remove_file(head).unwrap();
    }
    let root_operation = "0".repeat(128);
    std::fs::write(heads.join(&root_operation), "").unwrap();

    let dest = daemon.tmp.path().join("backup");
    let (_, manifest) = backup(&daemon, &dest, "").await;
    assert_eq!(manifest.repo(&repo.id).unwrap().op_heads, [root_operation]);
}

/// Every file and link under `dirs`, links not followed: a file's bytes, a
/// link's target.
fn tree(dirs: &[&Path]) -> BTreeMap<PathBuf, Vec<u8>> {
    // The history index is left out: a task of the daemon that its stop does not wait for
    // may still be settling it, and restore never opens it.
    let history = |entry: &walkdir::DirEntry| {
        entry
            .file_name()
            .to_string_lossy()
            .starts_with("history.sqlite3")
    };
    dirs.iter()
        .flat_map(|dir| walkdir::WalkDir::new(dir).follow_root_links(false))
        .map(Result::unwrap)
        .filter(|entry| !entry.file_type().is_dir() && !history(entry))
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

/// A link deeper in `.git/objects` leads to data the backup does not hold: the
/// backup deletes nothing and lists the repository as missing. A backup that
/// holds such a link, as earlier releases wrote one, a restore refuses.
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
            let dest = daemon.tmp.path().join(format!("backup-{name}"));
            backup(&daemon, &dest, &repo).await;
            let moved = link_out(&daemon, &root, &inner, relative);
            let before = tree(&[&root, &moved]);
            assert!(before.keys().any(|path| path.starts_with(&moved)));
            let partial = daemon.tmp.path().join(format!("partial-{name}"));
            let error = backup_error(&daemon, &partial).await;
            assert_eq!(error.reason(), "BACKUP_PARTIAL", "{error:?}");
            let manifest = Manifest::read(&partial).unwrap();
            let why = why_missing(&manifest, &repo);
            assert!(why.contains("a link to data"), "{why}");
            assert_unchanged(&before, &tree(&[&root, &moved]));

            // What an earlier release wrote: the link itself.
            let held = dest
                .join("repos")
                .join(&repo)
                .join("git/objects")
                .join(name);
            std::fs::remove_dir_all(&held).unwrap();
            let target = std::fs::read_link(root.join(&inner)).unwrap();
            std::os::unix::fs::symlink(target, &held).unwrap();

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
        ("git/packed-refs", unrelated.join("exclude")),
        ("git/reftable", unrelated.clone()),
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

/// A `.git` that is a `gitdir:` file, as in a git worktree or a submodule, has
/// its git data elsewhere: the repository is missing, not backed up as that file.
#[tokio::test(flavor = "multi_thread")]
async fn a_repository_whose_git_is_a_gitdir_file_is_missing() {
    GIT_ONLY.announce();
    let (daemon, good) = fixture_on(GIT_ONLY).await;
    let repo = register(&daemon, "absorbed", init_colocated).await;
    let elsewhere = daemon.tmp.path().join("elsewhere.git");
    std::fs::rename(repo.root.join(".git"), &elsewhere).unwrap();
    let file = format!("gitdir: {}\n", elsewhere.display());
    std::fs::write(repo.root.join(".git"), file).unwrap();

    let dest = daemon.tmp.path().join("backup");
    let error = backup_error(&daemon, &dest).await;
    assert_eq!(error.reason(), "BACKUP_PARTIAL", "{error:?}");
    let manifest = Manifest::read(&dest).unwrap();
    let why = why_missing(&manifest, &repo.id);
    assert!(why.contains("`gitdir:` file"), "{why}");
    assert!(manifest.repo(&good.id).is_some(), "{manifest:?}");
    assert!(!dest.join("repos").join(&repo.id).exists());
}

/// A `.git` that links into `.jj/repo` goes with it: the backup holds the
/// `store/git` that `git_target` names, so it restores into an empty place, and
/// a restore over the link is refused before anything changes.
#[tokio::test(flavor = "multi_thread")]
async fn a_git_that_links_into_jj_repo_restores_elsewhere_and_is_not_restored_over() {
    let (daemon, _) = colocated().await;
    let root = daemon.tmp.path().join("linked");
    std::fs::create_dir(&root).unwrap();
    let at = root.clone();
    tokio::task::spawn_blocking(move || {
        pollster::block_on(Repo::init_internal_git(&at, &test_settings())).unwrap();
    })
    .await
    .unwrap();
    std::os::unix::fs::symlink(".jj/repo/store/git", root.join(".git")).unwrap();
    let root = std::fs::canonicalize(&root).unwrap();
    let (repo, commit) = register_with_work(&daemon, &root).await;
    let dest = daemon.tmp.path().join("backup");
    let (_, manifest) = backup(&daemon, &dest, &repo).await;
    assert!(!manifest.repos[0].colocated, "{manifest:?}");

    let stopped = daemon.stop_keeping().await;
    let state_dir = stopped.config.paths.state_dir.clone();
    let empty = stopped.tmp.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    let mut opts = options(&stopped.config, &stopped.tmp.path().join("another-state"));
    opts.root = Some(empty.clone());
    run_restore(&dest, opts).await.unwrap();
    assert!(has_commit(&empty, &commit).await);

    let mut opts = options(&stopped.config, &state_dir);
    opts.force = true;
    let before = tree(&[&root, &state_dir]);
    let error = run_restore(&dest, opts.clone()).await.unwrap_err();
    let RestoreError::LivePath { source, .. } = &error else {
        panic!("{error:?}");
    };
    assert!(
        source.to_string().contains("leads into .jj/repo"),
        "{source}"
    );
    assert_unchanged(&before, &tree(&[&root, &state_dir]));

    std::fs::remove_file(root.join(".git")).unwrap();
    run_restore(&dest, opts).await.unwrap();
    assert!(has_commit(&root, &commit).await);
}

/// A backup inside a directory the restore moves aside would be moved away from
/// under it: refused before anything changes.
#[tokio::test(flavor = "multi_thread")]
async fn a_backup_inside_what_a_restore_moves_is_refused() {
    let (daemon, root) = colocated().await;
    let (repo, _) = register_with_work(&daemon, &root).await;
    let inside_jj = root.join(".jj/repo/backup");
    backup(&daemon, &inside_jj, &repo).await;
    let stopped = daemon.stop_keeping().await;
    let state_dir = stopped.config.paths.state_dir.clone();
    let mut opts = options(&stopped.config, &state_dir);
    opts.force = true;
    let link = stopped.tmp.path().join("link-to-backup");
    std::os::unix::fs::symlink(&inside_jj, &link).unwrap();

    // Reading the backup's database leaves SQLite's files beside it.
    let unchanged_but_for_sqlite = || {
        let mut files = tree(&[&root, &state_dir]);
        files.retain(|path, _| {
            let name = path.to_string_lossy();
            !(name.ends_with("-wal") || name.ends_with("-shm"))
        });
        files
    };
    let refused = async |from: &Path| {
        let before = unchanged_but_for_sqlite();
        let error = run_restore(from, opts.clone()).await.unwrap_err();
        assert!(
            matches!(&error, RestoreError::BackupInTheWay { .. }),
            "{error:?}"
        );
        assert_unchanged(&before, &unchanged_but_for_sqlite());
    };
    refused(&inside_jj).await;
    refused(&link).await;

    let artifacts = state_dir.join("repos").join(&repo).join("artifacts");
    std::fs::create_dir_all(&artifacts).unwrap();
    std::fs::rename(&inside_jj, artifacts.join("backup")).unwrap();
    refused(&artifacts.join("backup")).await;
}

/// A restore that fails once it has replaced things says it is not finished and
/// names what it set aside; run again, it finishes.
#[tokio::test(flavor = "multi_thread")]
async fn a_restore_that_fails_after_the_swap_names_what_it_set_aside() {
    use std::os::unix::fs::PermissionsExt as _;
    let (daemon, root) = colocated().await;
    let (repo, commit) = register_with_work(&daemon, &root).await;
    git(&root, &["update-ref", "refs/heads/foo", &commit]);
    // Restored after the one that fails.
    let later = colocated_at(&daemon.tmp.path().join("later")).await;
    register_with_work(&daemon, &later).await;
    let dest = daemon.tmp.path().join("backup");
    backup(&daemon, &dest, "").await;
    let stopped = daemon.stop_keeping().await;
    let state_dir = stopped.config.paths.state_dir.clone();
    let mut opts = options(&stopped.config, &state_dir);
    opts.force = true;

    // As `refs/heads` is after a `sudo git`: the check cannot see it.
    let heads = root.join(".git/refs/heads");
    let mode = |mode| std::fs::set_permissions(&heads, std::fs::Permissions::from_mode(mode));
    mode(0o500).unwrap();
    if std::fs::write(heads.join("probe"), "").is_ok() {
        return; // Root writes anyway.
    }
    let error = run_restore(&dest, opts.clone()).await.unwrap_err();
    mode(0o755).unwrap();

    let RestoreError::Unfinished { replaced, .. } = &error else {
        panic!("{error:?}");
    };
    let aside = |dir: &Path| {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.to_string_lossy().contains(".replaced-"))
            .collect::<Vec<_>>()
    };
    let on_disk = [aside(&state_dir), aside(&root.join(".jj"))].concat();
    assert_eq!(on_disk.len(), replaced.len(), "{on_disk:?} {replaced:?}");
    let said = error.to_string();
    assert!(said.contains("not finished"), "{said}");
    let not_restored = format!("not restored: {}, {}", root.display(), later.display());
    assert!(said.contains(&not_restored), "{repo}: {said}");
    let staged: Vec<_> = std::fs::read_dir(later.join(".jj"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.starts_with("repo."))
        .collect();
    assert!(staged.is_empty(), "{staged:?}");
    for path in &on_disk {
        assert!(said.contains(path.to_str().unwrap()), "{said}");
    }
    assert_eq!(error.kind(), ErrorKind::PermissionDenied, "{error:?}");

    run_restore(&dest, opts).await.unwrap();
    assert!(has_commit(&root, &commit).await);
}

/// A live directory or link of a `store/git` that is kept in place of the
/// backup's link is kept whole: lock and temporary files, modes, and the link.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_kept_in_the_internal_git_store_is_kept_whole() {
    use std::os::unix::fs::PermissionsExt as _;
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
    let outside = std::fs::canonicalize(daemon.tmp.path()).unwrap();
    let git_dir = root.join(".jj/repo/store/git");
    let (info, config) = (git_dir.join("info"), git_dir.join("config"));
    for (live, away) in [(&info, "info"), (&config, "config")] {
        std::fs::create_dir_all(&info).unwrap();
        std::fs::rename(live, outside.join(away)).unwrap();
        std::os::unix::fs::symlink(outside.join(away), live).unwrap();
    }
    let (repo, _) = register_with_work(&daemon, &root).await;
    let dest = daemon.tmp.path().join("backup");
    backup(&daemon, &dest, &repo).await;
    let stopped = daemon.stop_keeping().await;

    std::fs::remove_file(&info).unwrap();
    std::fs::create_dir_all(info.join("deeper")).unwrap();
    let names = ["a.lock", ".tmp-a", "deeper/b.lock"];
    for name in names {
        std::fs::write(info.join(name), "live\n").unwrap();
    }
    let set = |path: &Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    set(&info.join("deeper"), 0o500);
    set(&info, 0o700);
    std::fs::remove_file(&config).unwrap();
    std::os::unix::fs::symlink(outside.join("another-config"), &config).unwrap();

    let mut opts = options(&stopped.config, &stopped.config.paths.state_dir);
    opts.force = true;
    let report = run_restore(&dest, opts).await.unwrap();
    assert_eq!(report.warnings.len(), 2, "{:#?}", report.warnings);
    assert!(report.warnings.iter().all(|it| it.contains("is kept")));
    for name in names {
        assert!(info.join(name).is_file(), "{name}");
    }
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode(&info), mode(&info.join("deeper"))), (0o700, 0o500));
    assert_eq!(
        std::fs::read_link(&config).unwrap(),
        outside.join("another-config")
    );
    set(&info.join("deeper"), 0o700);
}

/// A live `config` that is a link of its own stays; the backup's link does not
/// replace it.
#[tokio::test(flavor = "multi_thread")]
async fn a_live_link_wins_over_a_link_that_is_not_data() {
    let (daemon, root) = colocated().await;
    let tmp = std::fs::canonicalize(daemon.tmp.path()).unwrap();
    let config = root.join(".git/config");
    std::fs::rename(&config, tmp.join("config")).unwrap();
    std::os::unix::fs::symlink(tmp.join("config"), &config).unwrap();
    let (repo, _) = register_with_work(&daemon, &root).await;
    let dest = daemon.tmp.path().join("backup");
    backup(&daemon, &dest, &repo).await;
    let stopped = daemon.stop_keeping().await;
    std::fs::copy(tmp.join("config"), tmp.join("new-config")).unwrap();
    std::fs::remove_file(&config).unwrap();
    std::os::unix::fs::symlink(tmp.join("new-config"), &config).unwrap();

    let mut opts = options(&stopped.config, &stopped.config.paths.state_dir);
    opts.force = true;
    let report = run_restore(&dest, opts).await.unwrap();
    assert_eq!(std::fs::read_link(&config).unwrap(), tmp.join("new-config"));
    assert_eq!(report.warnings.len(), 1, "{:#?}", report.warnings);
    assert!(
        report.warnings[0].contains("is kept as it is"),
        "{:#?}",
        report.warnings
    );
}

/// A link out of the repository where a restore needs data, at any depth, would
/// be refused by the restore: the repository is missing from the backup.
#[tokio::test(flavor = "multi_thread")]
async fn a_link_a_restore_would_refuse_makes_the_repository_missing() {
    GIT_ONLY.announce();
    let (daemon, good) = fixture_on(GIT_ONLY).await;
    let outside = daemon.tmp.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    let mut linked = Vec::new();
    for (name, inner) in [
        ("refs", ".git/refs/heads"),
        ("operations", ".jj/repo/op_store/operations"),
    ] {
        let repo = register(&daemon, name, init_colocated).await;
        let path = repo.root.join(inner);
        std::fs::rename(&path, outside.join(name)).unwrap();
        std::os::unix::fs::symlink(outside.join(name), &path).unwrap();
        linked.push((repo, inner));
    }

    let dest = daemon.tmp.path().join("backup");
    let error = backup_error(&daemon, &dest).await;
    assert_eq!(error.reason(), "BACKUP_PARTIAL", "{error:?}");
    let manifest = Manifest::read(&dest).unwrap();
    for (repo, inner) in linked {
        let why = why_missing(&manifest, &repo.id);
        assert!(why.contains(inner), "{why}");
        assert!(why.contains("a link to data"), "{why}");
    }
    assert!(manifest.repo(&good.id).is_some(), "{manifest:?}");
}

/// Adds the jj workspace `second` to the repository at `main`.
fn add_jj_workspace(main: &Path, second: &Path) {
    std::fs::create_dir(second).unwrap();
    pollster::block_on(async {
        let repo = Repo::open(main, &test_settings()).await.unwrap();
        let at = repo.head().loader().load_at_head(None).await.unwrap();
        jj_lib::workspace::Workspace::init_workspace_with_existing_repo(
            second,
            repo.repo_path(),
            &at,
            &*jj_lib::default_backend_factories::default_working_copy_factory(),
            jj_lib::ref_name::WorkspaceNameBuf::from("second"),
            None,
        )
        .await
        .unwrap();
    });
}

/// #773: a second jj workspace of a colocated repository, registered by itself,
/// has its git data in the first one's `.git`, outside its root. It is listed,
/// and the manifest names what the backup does not hold.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_workspace_of_a_colocated_repository_names_its_git_directory() {
    GIT_ONLY.announce();
    let (daemon, _) = fixture_on(GIT_ONLY).await;
    let main = daemon.tmp.path().join("main");
    let at = main.clone();
    let second = register(&daemon, "second", move |second| {
        init_colocated(&at);
        add_jj_workspace(&at, second);
    })
    .await;

    let dest = daemon.tmp.path().join("backup");
    backup(&daemon, &dest, "").await;
    let manifest = Manifest::read(&dest).unwrap();
    let entry = manifest.repo(&second.id).unwrap();
    let git_dir = std::fs::canonicalize(&main).unwrap().join(".git");
    assert!(!entry.colocated);
    assert_eq!(entry.left_out, [git_dir]);
    assert!(!dest.join("repos").join(&second.id).join("git").exists());
}

/// #773: a repository `jj git init --git-repo <elsewhere>` made, registered from
/// its only workspace, is listed with its git directory left out.
#[tokio::test(flavor = "multi_thread")]
async fn a_repository_on_an_outside_git_repository_names_it() {
    GIT_ONLY.announce();
    let (daemon, _) = fixture_on(GIT_ONLY).await;
    let elsewhere = daemon.tmp.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    git(&elsewhere, &["init", "--quiet"]);
    let git_dir = std::fs::canonicalize(&elsewhere).unwrap().join(".git");
    let at = git_dir.clone();
    let repo = register(&daemon, "on-elsewhere", move |root| {
        std::fs::create_dir(root).unwrap();
        pollster::block_on(jj_lib::workspace::Workspace::init_external_git(
            &test_settings(),
            root,
            jj_lib::ref_name::WorkspaceName::DEFAULT,
            &at,
        ))
        .unwrap();
    })
    .await;

    let dest = daemon.tmp.path().join("backup");
    backup(&daemon, &dest, "").await;
    let manifest = Manifest::read(&dest).unwrap();
    assert_eq!(manifest.repo(&repo.id).unwrap().left_out, [git_dir]);
}

/// #774: two registered workspaces of one repository share its `.jj/repo`, which
/// a whole restore puts back once.
#[tokio::test(flavor = "multi_thread")]
async fn a_restore_of_two_workspaces_of_one_repository_restores_it_once() {
    GIT_ONLY.announce();
    let (daemon, _) = fixture_on(GIT_ONLY).await;
    let main = register(&daemon, "main", init_colocated).await;
    let at = main.root.clone();
    register(&daemon, "second", move |second| {
        add_jj_workspace(&at, second);
    })
    .await;
    let dest = daemon.tmp.path().join("backup");
    backup(&daemon, &dest, "").await;
    // `.jj/repo` comes from the copy made with `.git`, whichever was copied last.
    let copy = dest.join("repos").join(&main.id).join("repo");
    std::fs::write(copy.join("from-the-colocated-copy"), "").unwrap();

    let stopped = daemon.stop_keeping().await;
    let mut opts = options(&stopped.config, &stopped.config.paths.state_dir);
    opts.force = true;
    let report = run_restore(&dest, opts).await.unwrap();
    assert_eq!(report.repos.len(), 3);
    let aside = std::fs::read_dir(main.root.join(".jj"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.starts_with("repo."))
        .collect::<Vec<_>>();
    assert_eq!(aside.len(), 1, "{aside:?}");
    assert!(aside[0].starts_with("repo.replaced-"), "{aside:?}");
    assert!(main.root.join(".jj/repo/from-the-colocated-copy").exists());
    open(&main.root).await;
    git(&main.root, &["fsck", "--full", "--strict"]);
}

/// Finding 2 of the third review: the drive a linked directory is on goes away during the
/// copy. What is left of it is not a whole repository.
#[tokio::test(flavor = "multi_thread")]
async fn a_linked_directory_that_goes_away_during_its_copy_is_missing() {
    for inner in [".git/objects", ".jj/repo/op_store", ".jj/repo/store/extra"] {
        let (daemon, root) = colocated().await;
        let (repo, _) = register_with_work(&daemon, &root).await;
        let drive = link_out(&daemon, &root, inner, false);
        let away = daemon.tmp.path().join("unplugged");
        let ran = change_during_copy(drive.clone(), 1, move || {
            std::fs::rename(drive, away).unwrap();
        });

        let dest = daemon.tmp.path().join("backup");
        let error = backup_error(&daemon, &dest).await;
        assert!(ran.load(Ordering::SeqCst), "{inner}");
        assert_eq!(error.reason(), "BACKUP_PARTIAL", "{inner}: {error:?}");
        let manifest = Manifest::read(&dest).unwrap();
        let why = why_missing(&manifest, &repo);
        assert!(why.contains("moved, replaced or removed"), "{inner}: {why}");
    }
}

/// Finding 3: a restore whose backup goes away, or loses a file, does not say it restored.
#[tokio::test(flavor = "multi_thread")]
async fn a_restore_whose_backup_goes_away_while_it_is_read_fails() {
    // What is being copied when it happens, and whether only that file goes.
    for (under, only_the_file) in [
        ("repo", false),
        // Before `.git` is looked for: none of it is copied.
        ("git", false),
        ("git/objects", false),
        ("git/objects", true),
    ] {
        let (daemon, root) = colocated().await;
        let (repo, _) = register_with_work(&daemon, &root).await;
        let dest = daemon.tmp.path().join("backup");
        backup(&daemon, &dest, "").await;
        let stopped = daemon.stop_keeping().await;
        std::fs::remove_dir_all(root.join(".git")).unwrap();
        std::fs::remove_dir_all(root.join(".jj/repo")).unwrap();

        let dest = std::fs::canonicalize(&dest).unwrap();
        let (from, away) = (dest.clone(), stopped.tmp.path().join("unplugged"));
        let ran = Arc::new(AtomicBool::new(false));
        let flag = ran.clone();
        let watched = dest.join("repos").join(&repo).join(under);
        on_backup_copy(move |path| {
            if path.starts_with(&watched) && !flag.swap(true, Ordering::SeqCst) {
                if only_the_file {
                    std::fs::remove_file(path).unwrap();
                } else {
                    std::fs::rename(&from, &away).unwrap();
                }
            }
        });
        let mut opts = options(&stopped.config, &stopped.config.paths.state_dir);
        opts.force = true;
        let restored = run_restore(&dest, opts).await;
        assert!(ran.load(Ordering::SeqCst), "{under}");
        assert!(restored.is_err(), "{under} {only_the_file}: {restored:?}");
    }
}

/// Every file at or below `dir`, with its bytes.
fn contents_of(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    tree(&[dir])
        .into_iter()
        .map(|(path, bytes)| (path.strip_prefix(dir).unwrap().to_owned(), bytes))
        .collect()
}

/// Finding 1: a live object that is cut off, or wrong at the right length, is not kept over
/// the backup's.
#[tokio::test(flavor = "multi_thread")]
async fn a_restore_over_damaged_objects_leaves_the_backup_s() {
    let (daemon, root) = colocated().await;
    register_with_work(&daemon, &root).await;
    git(&root, &["repack", "-a", "-d", "-q"]);
    git(&root, &["multi-pack-index", "write"]);
    std::fs::write(root.join("loose"), "a loose object\n").unwrap();
    git(&root, &["hash-object", "-w", "loose"]);
    // A file whose name does not fix what it holds, the live repository's to change.
    let note = root.join(".git/objects/info/note");
    std::fs::write(&note, "as backed up\n").unwrap();
    let dest = daemon.tmp.path().join("backup");
    backup(&daemon, &dest, "").await;
    let stopped = daemon.stop_keeping().await;
    let objects = root.join(".git/objects");
    let whole = contents_of(&objects);
    let damaged: Vec<&PathBuf> = whole
        .keys()
        .filter(|path| !path.starts_with("info"))
        .collect();
    assert!(
        damaged
            .iter()
            .any(|path| path.extension().is_some_and(|it| it == "pack")),
        "{damaged:?}"
    );
    assert!(
        damaged
            .iter()
            .any(|path| path.ends_with("multi-pack-index"))
    );
    std::fs::write(&note, "changed since\n").unwrap();
    for (index, path) in damaged.iter().enumerate() {
        let file = objects.join(path);
        let mut bytes = whole[*path].clone();
        // Cut off, or the same length with a byte turned over. An index of the packs is
        // told from a newer one only when cut off.
        if index % 2 == 0 || path.ends_with("multi-pack-index") {
            bytes.truncate(bytes.len() / 2);
        } else {
            *bytes.last_mut().unwrap() ^= 0xff;
        }
        std::fs::remove_file(&file).unwrap();
        std::fs::write(&file, bytes).unwrap();
    }

    let mut opts = options(&stopped.config, &stopped.config.paths.state_dir);
    opts.force = true;
    run_restore(&dest, opts).await.unwrap();
    let after = contents_of(&objects);
    for path in damaged {
        assert!(after.get(path) == whole.get(path), "{}", path.display());
    }
    assert_eq!(std::fs::read_to_string(&note).unwrap(), "changed since\n");
    git(&root, &["fsck", "--full", "--strict"]);
}

/// The backup's copy can be the damaged one: it never goes over the file the repository has.
#[tokio::test(flavor = "multi_thread")]
async fn a_restore_keeps_the_file_whose_backup_copy_is_damaged() {
    type Damage = fn(&mut Vec<u8>);
    let (daemon, root) = colocated().await;
    let (repo, _) = register_with_work(&daemon, &root).await;
    git(&root, &["repack", "-a", "-d", "-q"]);
    std::fs::write(root.join("loose"), "a loose object\n").unwrap();
    git(&root, &["hash-object", "-w", "loose"]);
    let dest = daemon.tmp.path().join("backup");
    backup(&daemon, &dest, "").await;
    let stopped = daemon.stop_keeping().await;
    let held = dest.join("repos").join(&repo).join("git/objects");
    let whole = contents_of(&held);
    let named: Vec<&PathBuf> = whole
        .keys()
        .filter(|path| !path.starts_with("info"))
        .collect();
    let extension = |wanted: &str| {
        let is_wanted = |path: &&PathBuf| path.extension().is_some_and(|it| it == wanted);
        named.iter().any(is_wanted)
    };
    assert!(extension("pack") && extension("idx"), "{named:?}");
    assert!(
        named.iter().any(|path| !path.starts_with("pack")),
        "{named:?}"
    );
    let objects = root.join(".git/objects");
    let before = contents_of(&objects);

    let damages: [(&str, Damage); 4] = [
        ("wrong bytes", |bytes| {
            let middle = bytes.len() / 2;
            bytes[middle] ^= 0xff;
        }),
        ("empty", |bytes| bytes.clear()),
        ("cut off", |bytes| bytes.truncate(bytes.len() / 2)),
        // A loose object then still inflates to what its name says.
        ("a byte short", |bytes| bytes.truncate(bytes.len() - 1)),
    ];
    for (how, damage) in damages {
        for path in &named {
            let mut bytes = whole[*path].clone();
            damage(&mut bytes);
            std::fs::remove_file(held.join(path)).unwrap();
            std::fs::write(held.join(path), bytes).unwrap();
        }
        let mut opts = options(&stopped.config, &stopped.config.paths.state_dir);
        opts.force = true;
        let report = run_restore(&dest, opts).await.unwrap();
        let after = contents_of(&objects);
        let named_damaged: BTreeSet<&Path> = report.damaged.iter().map(PathBuf::as_path).collect();
        let expected: Vec<PathBuf> = named.iter().map(|path| held.join(path)).collect();
        assert_eq!(
            named_damaged,
            expected.iter().map(PathBuf::as_path).collect(),
            "{how}"
        );
        let overwritten: Vec<&&PathBuf> = named
            .iter()
            .filter(|path| after.get(**path) != before.get(**path))
            .collect();
        assert!(overwritten.is_empty(), "{how}: {overwritten:?}");
        git(&root, &["fsck", "--full", "--strict"]);
    }
}

/// The entries of `dir` that a restore staged.
fn staged_in(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.contains(".restore"))
        .collect()
}

/// Finding 4: a restore that fails before it replaces anything leaves nothing it staged, the
/// copy that failed included.
#[tokio::test(flavor = "multi_thread")]
async fn a_restore_that_fails_before_the_swap_leaves_nothing_staged() {
    use std::os::unix::fs::PermissionsExt as _;
    let (daemon, root) = colocated().await;
    let (repo, _) = register_with_work(&daemon, &root).await;
    let dest = daemon.tmp.path().join("backup");
    backup(&daemon, &dest, "").await;
    let stopped = daemon.stop_keeping().await;
    let state_dir = stopped.config.paths.state_dir.clone();
    let operation = dest
        .join("repos")
        .join(&repo)
        .join("repo/op_store/operations");
    let operation = std::fs::read_dir(operation).unwrap().next().unwrap();
    let operation = operation.unwrap().path();
    let chmod = |mode| {
        std::fs::set_permissions(&operation, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    let restore = || {
        let mut opts = options(&stopped.config, &state_dir);
        opts.force = true;
        run_restore(&dest, opts)
    };

    // The staged copy itself cannot be made. Root can read the file, so it fails nowhere.
    chmod(0o000);
    if std::fs::File::open(&operation).is_err() {
        restore().await.unwrap_err();
        assert_eq!(staged_in(&root.join(".jj")), Vec::<String>::new());
    }
    chmod(0o600);

    // The database cannot be copied, with no old one set aside.
    std::fs::remove_file(&stopped.config.paths.db).unwrap();
    let in_the_way = stopped.config.paths.db.with_extension("sqlite3.restore");
    std::fs::create_dir_all(in_the_way.join("something")).unwrap();
    restore().await.unwrap_err();
    assert_eq!(staged_in(&root.join(".jj")), Vec::<String>::new());
}

/// Finding 5: with both workspaces in the backup, neither backup nor restore says the second
/// one's git directory is left out.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_workspace_whose_git_directory_is_in_the_backup_says_so() {
    GIT_ONLY.announce();
    let (daemon, _) = fixture_on(GIT_ONLY).await;
    let main = register(&daemon, "main", init_colocated).await;
    let at = main.root.clone();
    let second = register(&daemon, "second", move |second| {
        add_jj_workspace(&at, second);
    })
    .await;
    let dest = daemon.tmp.path().join("backup");
    backup(&daemon, &dest, "").await;
    let manifest = manifest_json(&dest);
    let entry = manifest["repos"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == second.id.as_str())
        .unwrap();
    assert_eq!(entry["git_in"], main.id.as_str(), "{entry}");
    assert_eq!(left_out(&dest, &second.id), Vec::<String>::new());

    let stopped = daemon.stop_keeping().await;
    let mut opts = options(&stopped.config, &stopped.config.paths.state_dir);
    opts.force = true;
    let report = run_restore(&dest, opts).await.unwrap();
    assert_eq!(report.left_out, []);
}

/// Finding 6: a second workspace cannot be restored by itself somewhere else, and the restore
/// says so before it changes anything.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_workspace_is_not_restored_alone_elsewhere() {
    GIT_ONLY.announce();
    let (daemon, _) = fixture_on(GIT_ONLY).await;
    let main = register(&daemon, "main", init_colocated).await;
    let at = main.root.clone();
    let second = register(&daemon, "second", move |second| {
        add_jj_workspace(&at, second);
    })
    .await;
    let dest = daemon.tmp.path().join("backup");
    backup(&daemon, &dest, "").await;
    let stopped = daemon.stop_keeping().await;
    let state_dir = stopped.config.paths.state_dir.clone();
    let elsewhere = stopped.tmp.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    let watched = [&main.root, &second.root, &state_dir, &elsewhere];
    let watched: Vec<&Path> = watched.iter().map(|path| path.as_path()).collect();
    let before = tree(&watched);

    let mut opts = options(&stopped.config, &state_dir);
    opts.force = true;
    opts.repo = Some(second.id.parse().unwrap());
    opts.root = Some(elsewhere.clone());
    let said = run_restore(&dest, opts).await.unwrap_err().to_string();
    assert!(said.contains(&main.id), "{said}");
    assert!(said.contains("--root"), "{said}");
    assert_unchanged(&before, &tree(&watched));
}

/// Links at `.git/config`, `.git/modules` and `.git/lfs` that lead outside are named by the
/// backup, as the restore names them.
#[tokio::test(flavor = "multi_thread")]
async fn a_backup_names_the_links_it_does_not_follow() {
    let (daemon, root) = colocated().await;
    let (repo, _) = register_with_work(&daemon, &root).await;
    let outside = std::fs::canonicalize(daemon.tmp.path())
        .unwrap()
        .join("outside");
    std::fs::create_dir_all(outside.join("modules")).unwrap();
    std::fs::create_dir_all(outside.join("lfs")).unwrap();
    std::fs::rename(root.join(".git/config"), outside.join("config")).unwrap();
    for name in ["config", "modules", "lfs"] {
        std::os::unix::fs::symlink(outside.join(name), root.join(".git").join(name)).unwrap();
    }
    let dest = daemon.tmp.path().join("backup");
    backup(&daemon, &dest, "").await;
    let named: BTreeSet<PathBuf> = left_out(&dest, &repo)
        .into_iter()
        .map(PathBuf::from)
        .collect();
    let expected = ["config", "lfs", "modules"].map(|name| outside.join(name));
    assert_eq!(named, expected.into_iter().collect());
}

/// Flips the middle byte of a file a restore or git may have made read-only.
fn damage(path: &Path) {
    let mut bytes = std::fs::read(path).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0xff;
    std::fs::remove_file(path).unwrap();
    std::fs::write(path, bytes).unwrap();
}

/// The file below `objects` that holds `object` loose.
fn loose_file(object: &str) -> PathBuf {
    Path::new(&object[..2]).join(&object[2..])
}

/// A loose object of the repository at `git_dir` that no ref reaches.
fn loose_object(git_dir: &Path, contents: &str) -> String {
    let file = git_dir.join("written");
    std::fs::write(&file, contents).unwrap();
    let object = git(git_dir, &["hash-object", "-w", file.to_str().unwrap()]);
    std::fs::remove_file(file).unwrap();
    object
}

/// The packs of `objects`, by name without their extension.
fn packs(objects: &Path) -> BTreeSet<PathBuf> {
    std::fs::read_dir(objects.join("pack"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|it| it == "pack"))
        .map(|path| path.with_extension(""))
        .collect()
}

async fn force_restore(stopped: &common::StoppedDaemon, dest: &Path) -> RestoreReport {
    let mut opts = options(&stopped.config, &stopped.config.paths.state_dir);
    opts.force = true;
    run_restore(dest, opts).await.unwrap()
}

fn says(report: &RestoreReport, words: &[&str]) -> bool {
    report
        .warnings
        .iter()
        .any(|warning| words.iter().all(|word| warning.contains(word)))
}

/// #795: a damaged file of the backup is not copied where the repository has none of that
/// name, so it does not stand in for the good copy the repository has elsewhere.
#[tokio::test(flavor = "multi_thread")]
async fn a_damaged_backup_file_is_not_copied_where_the_repository_has_none() {
    let (daemon, root) = colocated().await;
    let (repo, _) = register_with_work(&daemon, &root).await;
    let dot_git = root.join(".git");
    let blob = loose_object(&dot_git, "kept loose\n");
    git(&root, &["update-ref", "refs/tags/blob", &blob]);
    let module = dot_git.join("modules/m");
    std::fs::create_dir_all(&module).unwrap();
    git(&module, &["init", "--quiet", "--bare"]);
    let lent = loose_object(&module, "of a submodule\n");
    let dest = daemon.tmp.path().join("backup");
    backup(&daemon, &dest, "").await;
    let stopped = daemon.stop_keeping().await;
    let held = dest.join("repos").join(&repo).join("git");
    let held_blob = held.join("objects").join(loose_file(&blob));
    let held_lent = held.join("modules/m/objects").join(loose_file(&lent));
    damage(&held_blob);
    damage(&held_lent);
    // The repair of a bad object: the good copy is now in a pack, and the loose name free.
    git(&root, &["repack", "-a", "-d", "-q"]);
    let live_blob = dot_git.join("objects").join(loose_file(&blob));
    assert!(!live_blob.exists());

    let report = force_restore(&stopped, &dest).await;
    assert!(!live_blob.exists(), "{report:#?}");
    assert_eq!(git(&root, &["cat-file", "blob", &blob]), "kept loose");
    git(&root, &["fsck", "--full", "--strict"]);
    // A submodule's objects are checked too: its good one stays.
    assert_eq!(git(&module, &["cat-file", "blob", &lent]), "of a submodule");
    assert!(report.damaged.contains(&held_lent), "{report:#?}");
    assert!(says(&report, &[held_blob.to_str().unwrap()]), "{report:#?}");
}

/// #795: where the restore makes the `.git`, a damaged loose object is left out, and a
/// damaged pack, which git still reads the rest of, is restored and named.
#[tokio::test(flavor = "multi_thread")]
async fn a_restore_that_makes_the_git_directory_names_what_is_damaged() {
    let (daemon, root) = colocated().await;
    let (repo, _) = register_with_work(&daemon, &root).await;
    let dot_git = root.join(".git");
    git(&root, &["repack", "-a", "-d", "-q"]);
    let blob = loose_object(&dot_git, "kept loose\n");
    let dest = daemon.tmp.path().join("backup");
    backup(&daemon, &dest, "").await;
    let stopped = daemon.stop_keeping().await;
    let held = dest.join("repos").join(&repo).join("git/objects");
    let held_blob = held.join(loose_file(&blob));
    let pack = packs(&held).pop_first().unwrap().with_extension("pack");
    damage(&held_blob);
    damage(&pack);
    std::fs::remove_dir_all(&dot_git).unwrap();

    let report = force_restore(&stopped, &dest).await;
    let restored = dot_git.join("objects");
    assert!(!restored.join(loose_file(&blob)).exists(), "{report:#?}");
    let live_pack = restored.join(pack.strip_prefix(&held).unwrap());
    assert_eq!(
        std::fs::read(&live_pack).unwrap(),
        std::fs::read(&pack).unwrap()
    );
    assert!(says(&report, &[held_blob.to_str().unwrap()]), "{report:#?}");
    assert!(says(&report, &[live_pack.to_str().unwrap()]), "{report:#?}");
    assert_eq!(staged_in(&root.join(".jj")), Vec::<String>::new());
}

/// #795: a whole pack, index or reverse index under another's name does not go over the
/// live one.
#[tokio::test(flavor = "multi_thread")]
async fn a_pack_under_another_name_does_not_replace_the_live_one() {
    let (daemon, root) = colocated().await;
    let (repo, _) = register_with_work(&daemon, &root).await;
    let objects = root.join(".git/objects");
    git(&root, &["repack", "-a", "-d", "-q"]);
    let first = packs(&objects);
    let blob = loose_object(&root.join(".git"), "in the second pack\n");
    git(&root, &["update-ref", "refs/tags/blob", &blob]);
    git(&root, &["repack", "-d", "-q"]);
    let second = packs(&objects).difference(&first).next().unwrap().clone();
    let first = first.into_iter().next().unwrap();
    let dest = daemon.tmp.path().join("backup");
    backup(&daemon, &dest, "").await;
    let stopped = daemon.stop_keeping().await;
    let held = dest.join("repos").join(&repo).join("git/objects");
    let held = |pack: &Path| held.join(pack.strip_prefix(&objects).unwrap());
    let mut wrong = Vec::new();
    for extension in ["pack", "idx", "rev"] {
        let to = held(&first).with_extension(extension);
        if !to.exists() {
            continue;
        }
        let other = std::fs::read(held(&second).with_extension(extension)).unwrap();
        std::fs::remove_file(&to).unwrap();
        std::fs::write(&to, other).unwrap();
        wrong.push(to);
    }
    assert!(wrong.len() >= 2, "{wrong:?}");
    let before = contents_of(&objects);

    let report = force_restore(&stopped, &dest).await;
    assert_eq!(contents_of(&objects), before, "{report:#?}");
    for file in wrong {
        assert!(report.damaged.contains(&file), "{report:#?}");
    }
    git(&root, &["fsck", "--full", "--strict"]);
}

/// #795: git once named packs otherwise, so a pack that does not hold its name's hash, live
/// and in the backup, is restored as any other.
#[tokio::test(flavor = "multi_thread")]
async fn a_pack_named_otherwise_is_still_restored() {
    let (daemon, root) = colocated().await;
    register_with_work(&daemon, &root).await;
    let objects = root.join(".git/objects");
    git(&root, &["repack", "-a", "-d", "-q"]);
    let pack = packs(&objects).pop_first().unwrap();
    let renamed = objects.join(format!("pack/pack-{}", "1".repeat(40)));
    for extension in ["pack", "idx", "rev"] {
        let from = pack.with_extension(extension);
        if from.exists() {
            std::fs::rename(from, renamed.with_extension(extension)).unwrap();
        }
    }
    let dest = daemon.tmp.path().join("backup");
    backup(&daemon, &dest, "").await;
    let stopped = daemon.stop_keeping().await;
    let before = contents_of(&objects);
    damage(&renamed.with_extension("pack"));
    std::fs::remove_file(renamed.with_extension("idx")).unwrap();

    let report = force_restore(&stopped, &dest).await;
    assert_eq!(report.damaged, Vec::<PathBuf>::new(), "{report:#?}");
    assert_eq!(contents_of(&objects), before, "{report:#?}");
    git(&root, &["fsck", "--full", "--strict"]);
}

/// The command a warning gives, run as a person would.
fn run_the_command(report: &RestoreReport, about: &Path) {
    let warning = report
        .warnings
        .iter()
        .find(|warning| warning.contains(about.to_str().unwrap()))
        .unwrap_or_else(|| panic!("nothing about {}: {report:#?}", about.display()));
    let command = warning.split('`').nth(1).unwrap();
    let status = std::process::Command::new("sh")
        .args(["-c", command])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .status()
        .unwrap();
    assert!(status.success(), "{command}");
}

/// #795: a damaged `multi-pack-index` or commit-graph is named with the command that writes
/// it again, and left as it is.
#[tokio::test(flavor = "multi_thread")]
async fn a_damaged_index_of_the_live_repository_is_named_with_its_repair() {
    let (daemon, root) = colocated().await;
    register_with_work(&daemon, &root).await;
    git(&root, &["repack", "-a", "-d", "-q"]);
    git(&root, &["multi-pack-index", "write"]);
    git(&root, &["commit-graph", "write", "--reachable"]);
    let dest = daemon.tmp.path().join("backup");
    backup(&daemon, &dest, "").await;
    let stopped = daemon.stop_keeping().await;
    let midx = root.join(".git/objects/pack/multi-pack-index");
    let graph = root.join(".git/objects/info/commit-graph");
    damage(&midx);
    damage(&graph);
    let bad = [
        std::fs::read(&midx).unwrap(),
        std::fs::read(&graph).unwrap(),
    ];

    let report = force_restore(&stopped, &dest).await;
    assert_eq!(
        [
            std::fs::read(&midx).unwrap(),
            std::fs::read(&graph).unwrap()
        ],
        bad
    );
    run_the_command(&report, &midx);
    run_the_command(&report, &graph);
    git(&root, &["fsck", "--full", "--strict"]);
}

/// #795: what a killed restore left is named, and nothing of it removed, since another
/// restore may be writing it.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_killed_restore_left_is_named_and_kept() {
    let (daemon, root) = colocated().await;
    register_with_work(&daemon, &root).await;
    let dest = daemon.tmp.path().join("backup");
    backup(&daemon, &dest, "").await;
    let stopped = daemon.stop_keeping().await;
    let left = [
        root.join(".jj/repo.restore-1"),
        root.join(".jj/git.restore-1"),
        root.join(".git/tmp_obj_reef_1.lock"),
        root.join(".git/objects/tmp_obj_reef_2.lock"),
    ];
    std::fs::create_dir(&left[0]).unwrap();
    std::fs::create_dir(&left[1]).unwrap();
    std::fs::write(&left[2], "cut").unwrap();
    std::fs::write(&left[3], "cut").unwrap();

    let report = force_restore(&stopped, &dest).await;
    for path in left {
        assert!(path.exists(), "{}", path.display());
        assert!(says(&report, &[path.to_str().unwrap()]), "{report:#?}");
    }
}

/// An empty commit of the repository at `git_dir`, named by nothing yet.
fn commit(git_dir: &Path, message: &str) -> String {
    let tree = git(git_dir, &["mktree"]);
    let who = ["-c", "user.name=a", "-c", "user.email=a@example.com"];
    let command = ["commit-tree", &tree, "-m", message];
    git(git_dir, &[who.as_slice(), &command].concat())
}

/// Each ref below `refs/reef/replaced/` of the repository at `git_dir`, without the time,
/// and what it names.
fn saved_refs(git_dir: &Path) -> BTreeSet<(String, String)> {
    let listed = git(
        git_dir,
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/reef/replaced",
        ],
    );
    listed
        .lines()
        .map(|line| {
            let (name, object) = line.split_once(' ').unwrap();
            let name = name.splitn(5, '/').nth(4).unwrap();
            (name.to_owned(), object.to_owned())
        })
        .collect()
}

/// #757: a forced restore keeps a name for every commit whose name it moves or removes, a
/// restore that fails part-way included, and jj does not show them.
#[tokio::test(flavor = "multi_thread")]
#[allow(
    clippy::too_many_lines,
    reason = "one repository with each kind of name"
)]
async fn a_forced_restore_never_removes_the_only_name_of_a_commit() {
    use std::os::unix::fs::PermissionsExt as _;
    let (daemon, root) = colocated().await;
    register_with_work(&daemon, &root).await;
    let dot_git = root.join(".git");
    let set = |name: &str, commit: &str| {
        git(&root, &["update-ref", name, commit]);
    };
    let old = commit(&dot_git, "backed up");
    set("refs/heads/main", &old);
    set("refs/tags/v1", &old);
    git(
        &root,
        &["symbolic-ref", "refs/heads/sym", "refs/heads/main"],
    );
    let linked = daemon.tmp.path().join("linked");
    let linked_text = linked.to_str().unwrap();
    git(
        &root,
        &["worktree", "add", "--quiet", "--detach", linked_text, &old],
    );
    let module = dot_git.join("modules/m");
    std::fs::create_dir_all(&module).unwrap();
    git(&module, &["init", "--quiet", "--bare"]);
    let module_old = commit(&module, "submodule, backed up");
    git(&module, &["update-ref", "refs/heads/main", &module_old]);
    // As `core.preferSymlinkRefs` writes a symbolic `HEAD`.
    std::fs::remove_file(module.join("HEAD")).unwrap();
    std::os::unix::fs::symlink("refs/heads/main", module.join("HEAD")).unwrap();
    git(&root, &["pack-refs", "--all"]);
    let dest = daemon.tmp.path().join("backup");
    backup(&daemon, &dest, "").await;
    let stopped = daemon.stop_keeping().await;

    let [main, topic, tag, detached, sym, work, later] =
        ["main", "topic", "tag", "detached", "sym", "linked", "later"]
            .map(|name| commit(&dot_git, name));
    set("refs/heads/main", &main);
    set("refs/heads/topic", &topic);
    set("refs/tags/v1", &tag);
    git(&root, &["symbolic-ref", "--delete", "refs/heads/sym"]);
    set("refs/heads/sym", &sym);
    // `topic`, `v1` and the rest are only in `packed-refs`, which the restore replaces.
    git(&root, &["pack-refs", "--all"]);
    set("refs/heads/later", &later);
    git(&root, &["update-ref", "--no-deref", "HEAD", &detached]);
    git(&linked, &["update-ref", "--no-deref", "HEAD", &work]);
    let module_new = commit(&module, "submodule, later");
    git(&module, &["update-ref", "refs/heads/main", &module_new]);
    let module_detached = commit(&module, "submodule, detached");
    std::fs::remove_file(module.join("HEAD")).unwrap();
    std::fs::write(module.join("HEAD"), format!("{module_detached}\n")).unwrap();
    std::fs::write(root.join(".jj/repo/op_heads/type"), "damaged").unwrap();

    // Fails at `refs/heads`, after `HEAD`: what was saved must be there already.
    let heads = dot_git.join("refs/heads");
    let mode = |mode| std::fs::set_permissions(&heads, std::fs::Permissions::from_mode(mode));
    mode(0o500).unwrap();
    if std::fs::write(heads.join("probe"), "").is_err() {
        let mut opts = options(&stopped.config, &stopped.config.paths.state_dir);
        opts.force = true;
        let error = run_restore(&dest, opts).await.unwrap_err();
        assert!(
            matches!(error, RestoreError::Unfinished { .. }),
            "{error:?}"
        );
    }
    mode(0o755).unwrap();
    let first = saved_refs(&dot_git);
    let copies_of_later = || {
        let listed = git(
            &root,
            &["for-each-ref", "--format=%(refname)", "refs/reef/replaced"],
        );
        listed
            .lines()
            .filter(|name| name.ends_with("/heads/later"))
            .count()
    };
    let before = copies_of_later();
    let report = force_restore(&stopped, &dest).await;

    let saved = saved_refs(&dot_git);
    assert!(first.is_subset(&saved), "{first:?} {saved:?}");
    for (name, commit) in [
        ("heads/main", &main),
        ("heads/topic", &topic),
        ("tags/v1", &tag),
        ("heads/sym", &sym),
        ("HEAD", &detached),
        ("worktrees/linked/HEAD", &work),
    ] {
        assert!(
            saved.contains(&(name.to_owned(), commit.clone())),
            "{name}: {saved:?} {report:#?}"
        );
    }
    // Left where it was, so the finished restore keeps no copy of it: only the one that
    // failed, which could not yet tell, did.
    assert_eq!(copies_of_later(), before, "{saved:?}");
    assert_eq!(git(&root, &["rev-parse", "refs/heads/later"]), later);
    assert_eq!(git(&root, &["rev-parse", "refs/heads/main"]), old);
    for saved in [("heads/main", &module_new), ("HEAD", &module_detached)] {
        let saved = (saved.0.to_owned(), saved.1.clone());
        assert!(
            saved_refs(&module).contains(&saved),
            "{saved:?} {report:#?}"
        );
    }

    // jj neither imports them nor shows their commits.
    jj_does_not_show(&root, &[&main, &topic, &tag, &detached, &sym, &work]);

    git(&root, &["reflog", "expire", "--expire=now", "--all"]);
    git(&root, &["gc", "--quiet", "--prune=now"]);
    for commit in [&main, &topic, &tag, &detached, &sym, &work, &later, &old] {
        git(&root, &["cat-file", "-e", commit]);
    }
    git(&module, &["gc", "--quiet", "--prune=now"]);
    git(&module, &["cat-file", "-e", &module_new]);
    git(&module, &["cat-file", "-e", &module_detached]);
}

/// With the `jj` on `PATH`, if there is one: imports the refs of the colocated repository at
/// `root` and looks at every commit jj then shows.
#[allow(clippy::print_stderr, reason = "a skipped check says so")]
fn jj_does_not_show(root: &Path, commits: &[&String]) {
    let jj = |args: &[&str]| {
        std::process::Command::new("jj")
            .arg("-R")
            .arg(root)
            .arg("--ignore-working-copy")
            .args(args)
            .env("JJ_CONFIG", "/dev/null")
            .output()
    };
    if jj(&["--version"]).is_err() {
        eprintln!("no jj on PATH: what jj shows is not looked at");
        return;
    }
    let imported = jj(&["git", "import"]).unwrap();
    assert!(imported.status.success(), "{imported:?}");
    let shown = jj(&[
        "log",
        "--no-graph",
        "-r",
        "all()",
        "-T",
        "commit_id ++ \"\\n\"",
    ])
    .unwrap();
    assert!(shown.status.success(), "{shown:?}");
    let shown = String::from_utf8(shown.stdout).unwrap();
    let bookmarks = jj(&["bookmark", "list", "--all-remotes"]).unwrap();
    assert!(bookmarks.status.success(), "{bookmarks:?}");
    assert!(!String::from_utf8_lossy(&bookmarks.stdout).contains("reef"));
    for commit in commits {
        assert!(!shown.contains(commit.as_str()), "{commit}");
    }
}

/// #757: reef cannot read git's reftable format, so it does not write over refs kept in it.
#[tokio::test(flavor = "multi_thread")]
async fn a_git_directory_with_reftables_is_refused_and_unchanged() {
    let (daemon, root) = colocated().await;
    register_with_work(&daemon, &root).await;
    let dest = daemon.tmp.path().join("backup");
    backup(&daemon, &dest, "").await;
    let stopped = daemon.stop_keeping().await;
    std::fs::create_dir(root.join(".git/reftable")).unwrap();
    std::fs::write(root.join(".git/reftable/tables.list"), "0x1.ref\n").unwrap();
    let state_dir = stopped.config.paths.state_dir.clone();
    let before = tree(&[&root.join(".git")]);

    let mut opts = options(&stopped.config, &state_dir);
    opts.force = true;
    let error = run_restore(&dest, opts).await.unwrap_err();
    assert!(matches!(error, RestoreError::LivePath { .. }), "{error:?}");
    assert!(
        ErrorChain(&error).to_string().contains("reftable"),
        "{error:?}"
    );
    assert_unchanged(&before, &tree(&[&root.join(".git")]));
}
