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

use std::collections::BTreeSet;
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

    // `--force` writes over a colocated repository's `.git`, so the hint says so (#746).
    let heads_type = root.join(".jj/repo/op_heads/type");
    let kept = std::fs::read(&heads_type).unwrap();
    Damage::HeadsType.apply(&root);
    let into = daemon_root(&state_dir);
    let error = run_restore(&dest, options(&stopped.config, &into))
        .await
        .unwrap_err();
    let hint = error.advice().expect("advice").hint;
    assert!(hint.contains("copy .git first"), "{hint}");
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
fn colocated(root: &Path) {
    std::fs::create_dir(root).unwrap();
    let mut repo = pollster::block_on(Repo::init_colocated_git(root, &test_settings())).unwrap();
    std::fs::write(root.join("a.txt"), "a\n").unwrap();
    pollster::block_on(repo.snapshot("snapshot")).unwrap();
}

/// A repository with its own git store, under `.jj/repo`.
fn internal(root: &Path) {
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
        let repo = register(&daemon, "moving", colocated).await;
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
        let make: fn(&Path) = if enable { internal } else { colocated };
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
    let repo = register(&daemon, "changing", colocated).await;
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
        internal(root);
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
        internal(root);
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
    let linked_directory = register(&daemon, "linked-directory", colocated).await;
    let linked_file = register(&daemon, "linked-file", internal).await;
    let linked_within = register(&daemon, "linked-within", internal).await;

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
        let repo = register(&daemon, &format!("typed-{number}"), internal).await;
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
