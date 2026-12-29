//! Watcher-driven snapshots end to end (R1.13): the scheduler, the
//! staleness policy, and the ignore rules, against a registered synthetic
//! repository. Numbered as the brief numbers them; test 12 is reef-lib's
//! `sibling_operation_is_reported`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

mod common;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::{GIT_ONLY, SyntheticRepo, TestBackend, TestDaemon, op_id, test_settings};
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPathBuf;
use reef_api::v1::{
    Attention, CreateWorkspaceRequest, IfNotJj, WatcherKind, Workspace, create_workspace_request,
};
#[cfg(target_os = "linux")]
use reef_api::v1::{Backend, WatchState};
use reef_daemon::model::WorkspaceId;
use reef_daemon::presence::DaemonKey;
use reef_daemon::snapshot::PauseGuard;
use reef_daemon::workspace::SnapshotSpec;

const NAME: &str = "Pat Example";
const EMAIL: &str = "pat@example.com";
use reef_lib::jj::oplog::OpEntry;
use reef_lib::jj::revset::RevisionError;
use reef_lib::jj::{CommitIdHex, Repo};
use reef_testing::synth::Preset;

const OWNER: &str = "tester@host";
const FALLBACK: Duration = Duration::from_secs(2);

/// A daemon with the brief's test intervals and a small registered repo on
/// `backend`. Watched workspaces get the same short fallback, so the tests
/// of lost events need not wait the default ten minutes.
async fn fixture_on(backend: TestBackend) -> (TestDaemon, SyntheticRepo) {
    fixture_with_on(backend, |_| {}).await
}

async fn fixture_with_on(
    backend: TestBackend,
    configure: impl FnOnce(&mut reef_daemon::config::Config),
) -> (TestDaemon, SyntheticRepo) {
    // Captured for the tests that count log lines;
    // `TEST_LOG=reef_daemon=debug` also shows the daemons' logs.
    common::logs();
    TestDaemon::with_synthetic_repo_and_on(backend, Preset::Small, |config| {
        intervals(config);
        configure(config);
    })
    .await
}

/// The brief's test intervals.
fn intervals(config: &mut reef_daemon::config::Config) {
    let watcher = &mut config.file.watcher;
    watcher.debounce = Duration::from_millis(100);
    watcher.min_interval = Duration::from_millis(100);
    watcher.fallback_interval = FALLBACK;
    watcher.watched_fallback_interval = FALLBACK;
}

/// The fixture's daemon with a registered repository colocated with git,
/// whose one commit has `README`; git-only tests use this.
async fn colocated_fixture() -> (TestDaemon, SyntheticRepo) {
    colocated_fixture_with(|_| {}).await
}

async fn colocated_fixture_with(
    configure: impl FnOnce(&mut reef_daemon::config::Config),
) -> (TestDaemon, SyntheticRepo) {
    GIT_ONLY.announce();
    common::logs();
    let daemon = TestDaemon::start_with(|config| {
        intervals(config);
        configure(config);
    })
    .await;
    let root = daemon.tmp.path().join("colocated");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("README"), "colocated\n").unwrap();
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
    let repo = SyntheticRepo {
        root: std::fs::canonicalize(&root).unwrap(),
        id: registered.repository.unwrap().id,
    };
    (daemon, repo)
}

async fn create(
    daemon: &TestDaemon,
    repo: &SyntheticRepo,
    start: Option<create_workspace_request::Start>,
) -> Workspace {
    daemon
        .client
        .create_workspace(CreateWorkspaceRequest {
            repo: repo.id.clone(),
            start,
            owner: OWNER.to_owned(),
            ..CreateWorkspaceRequest::default()
        })
        .await
        .unwrap()
        .workspace
        .unwrap()
}

fn id_of(ws: &Workspace) -> WorkspaceId {
    ws.id.parse().unwrap()
}

fn write(ws: &Workspace, path: &str, contents: &str) {
    let path = Path::new(&ws.path).join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

async fn inspect(daemon: &TestDaemon, repo: &SyntheticRepo, ws: &Workspace) -> Workspace {
    daemon
        .client
        .inspect_workspace(&repo.id, &ws.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap()
}

/// Opens the registered root's own jj workspace at head, off the runtime.
async fn open(root: &Path) -> Repo {
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || {
        pollster::block_on(Repo::open(&root, &test_settings())).unwrap()
    })
    .await
    .unwrap()
}

async fn op_log(root: &Path) -> Vec<OpEntry> {
    let repo = open(root).await;
    tokio::task::spawn_blocking(move || pollster::block_on(repo.op_log(500)).unwrap())
        .await
        .unwrap()
}

/// The snapshot operations recorded for `ws`.
async fn snapshot_ops(root: &Path, ws: &Workspace) -> Vec<OpEntry> {
    let description = format!("reef: snapshot workspace {}", ws.id);
    op_log(root)
        .await
        .into_iter()
        .filter(|op| op.description == description)
        .collect()
}

/// Whether `path` is in `commit`'s tree.
async fn tree_has(root: &Path, commit: &str, path: &str) -> bool {
    let repo = open(root).await;
    let (commit, path) = (commit.to_owned(), path.to_owned());
    tokio::task::spawn_blocking(move || {
        let head = repo.head();
        let id = CommitId::try_from_hex(&commit).unwrap();
        let commit = head.store().get_commit(&id).unwrap();
        let path = RepoPathBuf::from_internal_string(path).unwrap();
        !pollster::block_on(commit.tree().path_value(&path))
            .unwrap()
            .is_absent()
    })
    .await
    .unwrap()
}

/// `commit`'s parents, as hex, in order.
async fn parents_of(root: &Path, commit: &str) -> Vec<String> {
    let repo = open(root).await;
    let commit = commit.to_owned();
    tokio::task::spawn_blocking(move || {
        let id = CommitId::try_from_hex(&commit).unwrap();
        repo.head()
            .store()
            .get_commit(&id)
            .unwrap()
            .parent_ids()
            .iter()
            .map(jj_lib::object_id::ObjectId::hex)
            .collect()
    })
    .await
    .unwrap()
}

/// Polls `check` every 50 ms until it holds, failing after `bound`.
async fn wait_for<F, Fut>(bound: Duration, what: &str, mut check: F) -> Duration
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let begun = Instant::now();
    loop {
        if check().await {
            return begun.elapsed();
        }
        assert!(begun.elapsed() < bound, "{what}: not within {bound:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// 1
#[tokio::test(flavor = "multi_thread")]
async fn write_is_snapshotted_within_debounce() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let ws = create(&daemon, &repo, None).await;
        assert_eq!(ws.last_snapshot_operation_id, "");
        write(&ws, "agent-wrote-this.txt", "hello\n");
        let waited = wait_for(Duration::from_secs(3), "a watcher snapshot", || async {
            !inspect(&daemon, &repo, &ws)
                .await
                .last_snapshot_operation_id
                .is_empty()
        })
        .await;
        eprintln!("write reached the operation log in {waited:.2?}");

        let row = inspect(&daemon, &repo, &ws).await;
        let log = op_log(&repo.root).await;
        let op = log
            .iter()
            .find(|op| op.id.as_str() == row.last_snapshot_operation_id)
            .expect("the snapshot's operation is in the log");
        assert!(op.is_snapshot);
        assert_eq!(
            op.description,
            format!("reef: snapshot workspace {}", ws.id)
        );
        assert!(tree_has(&repo.root, &row.commit_id, "agent-wrote-this.txt").await);
    }
}

// 2
#[tokio::test(flavor = "multi_thread")]
async fn burst_coalesces() {
    for backend in TestBackend::ALL {
        backend.announce();
        // At the shipped pacing. A workspace's snapshots start at least
        // `min_interval` apart, and the notify debounce is per path, not a
        // quiet time, so a burst of new files is snapshotted about once per
        // `min_interval` for as long as it lasts: the fixture's 100 ms gave 4
        // and 5 for bursts of 0.7 and 1.2 s on CI. At the shipped 1 s, a third
        // snapshot starts no earlier than 3 s after create, by when the last
        // path's event (at most the burst's 1.5 s plus `debounce`) is in, so
        // three hold for any burst this test allows.
        let shipped = reef_daemon::config::WatcherSection::default();
        let (debounce, min_interval) = (shipped.debounce, shipped.min_interval);
        let (daemon, repo) = fixture_with_on(backend, |config| {
            config.file.watcher.debounce = debounce;
            config.file.watcher.min_interval = min_interval;
        })
        .await;
        let ws = create(&daemon, &repo, None).await;
        let begun = Instant::now();
        for i in 0..1000 {
            write(&ws, &format!("burst/{}/{i}.txt", i % 10), "x\n");
        }
        let burst = begun.elapsed();
        assert!(
            burst < Duration::from_millis(1500),
            "the burst took {burst:?}"
        );
        let (d, r, w) = (&daemon, &repo, &ws);
        wait_for(
            Duration::from_secs(20),
            "the burst's last file",
            || async move {
                let row = inspect(d, r, w).await;
                tree_has(&r.root, &row.commit_id, "burst/9/999.txt").await
            },
        )
        .await;
        // Long enough for another snapshot to have started, were one coming.
        tokio::time::sleep(debounce + min_interval * 2).await;
        let ops = snapshot_ops(&repo.root, &ws).await;
        assert!(
            (1..=3).contains(&ops.len()),
            "{} snapshot operations for a burst written in {burst:?}",
            ops.len()
        );
    }
}

// 3
#[tokio::test(flavor = "multi_thread")]
async fn excluded_paths_do_not_trigger() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let ws = create(&daemon, &repo, None).await;
        let snapshots = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (sink, id) = (std::sync::Arc::clone(&snapshots), id_of(&ws));
        daemon
            .handle
            .state()
            .manager
            .scheduler()
            .on_snapshot(Box::new(move |outcome| {
                if outcome.workspace == id {
                    sink.lock().unwrap().push(outcome.paths_count);
                }
            }));
        // What R1.19 reads from `reef.toml` at create.
        daemon
            .handle
            .state()
            .manager
            .set_snapshot_spec(
                id_of(&ws),
                SnapshotSpec {
                    excludes: vec!["target/".to_owned()],
                    mounts: vec![],
                },
            )
            .await
            .unwrap();
        for i in 0..100 {
            write(&ws, &format!("target/debug/{i}.o"), "obj\n");
        }
        tokio::time::sleep(FALLBACK + Duration::from_secs(1)).await;
        // The scan ignores the files too, so an operation count cannot tell a
        // triggered snapshot from none: the hook sees what triggered each one.
        let seen = snapshots.lock().unwrap().clone();
        assert!(
            seen.iter().all(|paths| *paths == 0),
            "no snapshot was triggered by events: {seen:?}"
        );
        assert!(!seen.is_empty(), "the fallback snapshot ran");
        assert_eq!(snapshot_ops(&repo.root, &ws).await.len(), 0);
        let snapshot = daemon
            .client
            .snapshot_workspace(&repo.id, &ws.id, "")
            .await
            .unwrap();
        assert!(!snapshot.changed, "excluded files are not snapshotted");
        assert!(!tree_has(&repo.root, &snapshot.commit_id, "target/debug/0.o").await);
    }
}

// 4
#[tokio::test(flavor = "multi_thread")]
async fn reefignore_is_honored() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let ws = create(&daemon, &repo, None).await;
        write(&ws, ".reefignore", "scratch/\n");
        write(&ws, "scratch/notes.txt", "private\n");
        write(&ws, "kept.txt", "kept\n");
        let snapshot = daemon
            .client
            .snapshot_workspace(&repo.id, &ws.id, "")
            .await
            .unwrap();
        let commit = snapshot.commit_id;
        assert!(tree_has(&repo.root, &commit, "kept.txt").await);
        assert!(tree_has(&repo.root, &commit, ".reefignore").await);
        assert!(!tree_has(&repo.root, &commit, "scratch/notes.txt").await);
    }
}

// 5
#[tokio::test(flavor = "multi_thread")]
async fn fallback_timer_catches_missed_events() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        daemon.handle.state().manager.scheduler().pause_watcher();
        let ws = create(&daemon, &repo, None).await;
        write(&ws, "missed.txt", "the watcher never saw this\n");
        let waited = wait_for(
            FALLBACK + Duration::from_secs(1),
            "a fallback snapshot",
            || async {
                !inspect(&daemon, &repo, &ws)
                    .await
                    .last_snapshot_operation_id
                    .is_empty()
            },
        )
        .await;
        eprintln!("fallback snapshot after {waited:.2?}");
        let row = inspect(&daemon, &repo, &ws).await;
        assert!(tree_has(&repo.root, &row.commit_id, "missed.txt").await);
    }
}

/// Two workspaces on one change: `a` a new change on the default start,
/// `b` editing `a`'s change.
async fn two_on_one_change(daemon: &TestDaemon, repo: &SyntheticRepo) -> (Workspace, Workspace) {
    let a = create(daemon, repo, None).await;
    let b = create(
        daemon,
        repo,
        Some(create_workspace_request::Start::Change(a.change_id.clone())),
    )
    .await;
    assert_eq!(a.commit_id, b.commit_id);
    (a, b)
}

/// Holds off automatic snapshots of `a` and `b`, then waits out any already
/// in flight (an explicit snapshot runs after it), so the test's own
/// snapshots see its writes first. Under load, creating `b` can outlast
/// `a`'s fallback interval.
async fn hold_both(
    daemon: &TestDaemon,
    repo: &SyntheticRepo,
    a: &Workspace,
    b: &Workspace,
) -> (PauseGuard, PauseGuard) {
    let scheduler = daemon.handle.state().manager.scheduler();
    let hold = (scheduler.pause(id_of(a)), scheduler.pause(id_of(b)));
    for ws in [a, b] {
        daemon
            .client
            .snapshot_workspace(&repo.id, &ws.id, "")
            .await
            .unwrap();
    }
    hold
}

// 6
#[tokio::test(flavor = "multi_thread")]
async fn stale_adopts_when_clean() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let (a, b) = two_on_one_change(&daemon, &repo).await;
        let _hold = hold_both(&daemon, &repo, &a, &b).await;
        write(&a, "from-a.txt", "a\n");
        let snapshot_a = daemon
            .client
            .snapshot_workspace(&repo.id, &a.id, "")
            .await
            .unwrap();
        assert!(snapshot_a.changed);

        let ops_before = op_log(&repo.root).await.len();
        let snapshot_b = daemon
            .client
            .snapshot_workspace(&repo.id, &b.id, "")
            .await
            .unwrap();
        assert!(!snapshot_b.changed);
        assert_eq!(snapshot_b.commit_id, snapshot_a.commit_id);
        assert_eq!(
            op_log(&repo.root).await.len(),
            ops_before,
            "no operation was written for b"
        );
        assert_eq!(
            std::fs::read_to_string(Path::new(&b.path).join("from-a.txt")).unwrap(),
            "a\n"
        );
        let row = inspect(&daemon, &repo, &b).await;
        assert!(!row.divergent);
        assert_eq!(row.attention(), Attention::Unspecified);
        assert_eq!(row.commit_id, snapshot_a.commit_id);
    }
}

// 7
#[tokio::test(flavor = "multi_thread")]
async fn stale_diverges_when_dirty() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let (a, b) = two_on_one_change(&daemon, &repo).await;
        let hold = hold_both(&daemon, &repo, &a, &b).await;
        write(&a, "from-a.txt", "a\n");
        write(&b, "from-b.txt", "b\n");
        let snapshot_a = daemon
            .client
            .snapshot_workspace(&repo.id, &a.id, "")
            .await
            .unwrap();
        let snapshot_b = daemon
            .client
            .snapshot_workspace(&repo.id, &b.id, "")
            .await
            .unwrap();
        assert!(snapshot_a.changed && snapshot_b.changed);
        drop(hold);

        let row_a = inspect(&daemon, &repo, &a).await;
        let row_b = inspect(&daemon, &repo, &b).await;
        assert!(!row_a.divergent);
        assert!(row_b.divergent);
        assert_eq!(row_b.attention(), Attention::Divergent);
        assert_eq!(row_a.change_id, row_b.change_id);
        let logs = common::logs();
        assert!(logs.has_line(&[&b.id, "had edits of its own"]));
        assert!(!logs.has_line(&[&b.id, "had no edits"]));

        let error = open(&repo.root)
            .await
            .resolve_revision(&a.change_id)
            .await
            .unwrap_err();
        let RevisionError::Ambiguous {
            commit_ids: commits,
            ..
        } = error
        else {
            panic!("expected a divergent change, got {error:?}");
        };
        let commits: BTreeSet<String> = commits.iter().map(ToString::to_string).collect();
        assert_eq!(
            commits,
            BTreeSet::from([snapshot_a.commit_id.clone(), snapshot_b.commit_id.clone()])
        );
        let (ca, cb) = (&snapshot_a.commit_id, &snapshot_b.commit_id);
        assert!(tree_has(&repo.root, ca, "from-a.txt").await);
        assert!(!tree_has(&repo.root, ca, "from-b.txt").await);
        assert!(tree_has(&repo.root, cb, "from-b.txt").await);
        assert!(!tree_has(&repo.root, cb, "from-a.txt").await);
        assert!(!Path::new(&b.path).join("from-a.txt").exists());
    }
}

/// Another jj client on the registered root, with every operation stamped
/// `stamp`: it loads the head now and describes workspace `ws`'s commit,
/// and commits when the returned sender is used.
async fn stale_describe(
    repo: &SyntheticRepo,
    ws: &Workspace,
    stamp: &str,
) -> (std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>) {
    use jj_lib::config::{ConfigLayer, ConfigSource};
    use jj_lib::default_backend_factories::{
        default_working_copy_factories, default_workspace_loader_factory,
    };
    let (root, name) = (repo.root.clone(), format!("reef-{}", ws.id));
    let layer = format!("debug.operation-timestamp = {stamp:?}");
    let (go, wait) = std::sync::mpsc::channel::<()>();
    let (loaded, is_loaded) = std::sync::mpsc::channel::<()>();
    let client = std::thread::spawn(move || {
        let mut config = test_settings().config().clone();
        config.add_layer(ConfigLayer::parse(ConfigSource::User, &layer).unwrap());
        let settings =
            jj_lib::settings::UserSettings::from_config_and_home_dir(config, None).unwrap();
        let workspace = default_workspace_loader_factory()
            .create(&root)
            .unwrap()
            .load(
                &settings,
                &reef_lib::jj::store_factories(std::sync::Arc::new(reef_lib::jj::NoSources)),
                &default_working_copy_factories(),
            )
            .unwrap();
        let head = pollster::block_on(workspace.repo_loader().load_at_head(None)).unwrap();
        let name = jj_lib::ref_name::WorkspaceName::new(&name);
        let id = head.view().get_wc_commit_id(name).unwrap();
        let commit = pollster::block_on(head.store().get_commit_async(id)).unwrap();
        let mut tx = head.start_transaction();
        let described = tx.repo_mut().rewrite_commit(&commit);
        pollster::block_on(described.set_description("another client's").write()).unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        loaded.send(()).unwrap();
        wait.recv().unwrap();
        pollster::block_on(tx.commit("another client's describe")).unwrap();
    });
    tokio::task::spawn_blocking(move || is_loaded.recv().unwrap())
        .await
        .unwrap();
    (go, client)
}

// Issue #344: another jj client loads the head, then the agent writes a
// file and Reef snapshots it, then the client commits a describe of the
// workspace's commit. Its clock is behind, so jj's merge of the two
// operation heads keeps the client's commit, made before the file. The
// workspace has no edits, but that commit did not come from its last
// snapshot: it keeps its file and diverges (ADR 0018, ADR 0087).
#[tokio::test(flavor = "multi_thread")]
async fn a_clean_workspace_keeps_its_file_over_an_older_rewrite() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let ws = create(&daemon, &repo, None).await;
        let _hold = daemon.handle.state().manager.scheduler().pause(id_of(&ws));
        write(&ws, "one.txt", "one\n");
        daemon
            .client
            .snapshot_workspace(&repo.id, &ws.id, "")
            .await
            .unwrap();
        let (go, client) = stale_describe(&repo, &ws, "2001-01-01T00:00:00+00:00").await;
        write(&ws, "two.txt", "two\n");
        let snapshot = daemon
            .client
            .snapshot_workspace(&repo.id, &ws.id, "")
            .await
            .unwrap();
        assert!(snapshot.changed);
        tokio::task::spawn_blocking(move || {
            go.send(()).unwrap();
            client.join().unwrap();
        })
        .await
        .unwrap();

        daemon
            .client
            .snapshot_workspace(&repo.id, &ws.id, "")
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(Path::new(&ws.path).join("two.txt"))
                .ok()
                .as_deref(),
            Some("two\n"),
            "the file stays on disk"
        );
        let row = inspect(&daemon, &repo, &ws).await;
        assert!(row.divergent, "the change says it diverged");
        assert_eq!(row.attention(), Attention::Divergent);
        assert_eq!(row.change_id, ws.change_id);
        assert!(
            tree_has(&repo.root, &row.commit_id, "two.txt").await,
            "and its commit has the file"
        );
        let error = open(&repo.root)
            .await
            .resolve_revision(&ws.change_id)
            .await
            .unwrap_err();
        assert!(
            matches!(error, RevisionError::Ambiguous { .. }),
            "the client's commit stays visible beside it: {error:?}"
        );
    }
}

/// The registered root as another jj client loads it.
fn jj_workspace(root: &Path) -> jj_lib::workspace::Workspace {
    use jj_lib::default_backend_factories::{
        default_working_copy_factories, default_workspace_loader_factory,
    };
    default_workspace_loader_factory()
        .create(root)
        .unwrap()
        .load(
            &test_settings(),
            &reef_lib::jj::store_factories(std::sync::Arc::new(reef_lib::jj::NoSources)),
            &default_working_copy_factories(),
        )
        .unwrap()
}

/// `jj undo --allow-cross-workspace` at the registered root, as the jj CLI
/// writes it: the view of `op`'s parent restored, described as the jj CLI
/// describes it, with no `reef.*` attributes.
async fn jj_undo(repo: &SyntheticRepo, op: &str) {
    use jj_lib::op_store::OperationId;
    let (root, op) = (repo.root.clone(), op.to_owned());
    tokio::task::spawn_blocking(move || {
        let workspace = jj_workspace(&root);
        let loader = workspace.repo_loader();
        let head = pollster::block_on(loader.load_at_head(None)).unwrap();
        let undone =
            pollster::block_on(loader.load_operation(&OperationId::try_from_hex(&op).unwrap()))
                .unwrap();
        let [parent] = undone.parent_ids() else {
            panic!("undoing a merge");
        };
        let parent = pollster::block_on(loader.load_operation(parent)).unwrap();
        let view = pollster::block_on(parent.view()).unwrap();
        let mut tx = head.start_transaction();
        tx.repo_mut().set_view(view.store_view().clone());
        let description = format!("undo: restore to operation {}", parent.id().hex());
        pollster::block_on(tx.commit(description)).unwrap();
    })
    .await
    .unwrap();
}

// Issue #357: the agent writes a file and Reef snapshots it, then someone
// runs `jj undo` at the root, which undoes that snapshot. The workspace has
// no edits, but the undo is another client's and rewrote nothing: it keeps
// its file and diverges.
#[tokio::test(flavor = "multi_thread")]
async fn a_clean_workspace_keeps_its_file_over_a_jj_undo() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let ws = create(&daemon, &repo, None).await;
        let _hold = daemon.handle.state().manager.scheduler().pause(id_of(&ws));
        write(&ws, "one.txt", "one\n");
        daemon
            .client
            .snapshot_workspace(&repo.id, &ws.id, "")
            .await
            .unwrap();
        write(&ws, "two.txt", "two\n");
        let snapshot = daemon
            .client
            .snapshot_workspace(&repo.id, &ws.id, "")
            .await
            .unwrap();
        assert!(snapshot.changed);
        jj_undo(&repo, op_id(snapshot.operation.as_ref())).await;

        daemon
            .client
            .snapshot_workspace(&repo.id, &ws.id, "")
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(Path::new(&ws.path).join("two.txt"))
                .ok()
                .as_deref(),
            Some("two\n"),
            "the file stays on disk"
        );
        let row = inspect(&daemon, &repo, &ws).await;
        assert!(row.divergent, "the change says it diverged");
        assert_eq!(row.attention(), Attention::Divergent);
        let logs = common::logs();
        assert!(logs.has_line(&[&ws.id, "had no edits, but did not follow"]));
        assert!(!logs.has_line(&[&ws.id, "had edits"]));
        assert!(
            tree_has(&repo.root, &row.commit_id, "two.txt").await,
            "and its commit has the file"
        );
    }
}

/// Runs git at `root` with `env` set and an identity (CI runners have none),
/// failing the test on an error; its standard output.
fn git(root: &Path, env: &[(&str, &Path)], args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .args(args)
        .env("GIT_AUTHOR_NAME", NAME)
        .env("GIT_AUTHOR_EMAIL", EMAIL)
        .env("GIT_COMMITTER_NAME", NAME)
        .env("GIT_COMMITTER_EMAIL", EMAIL)
        .envs(env.iter().copied())
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

/// `git commit --amend` of `branch` at `root` that sets `path` to
/// `contents`. The new commit keeps the old one's headers, jj's change id
/// among them, as git's amend does. Returns its id.
fn git_amend(root: &Path, branch: &str, path: &str, contents: &str) -> String {
    let scratch = tempfile::tempdir().unwrap();
    let file = scratch.path().join("object");
    let file_arg = file.to_str().unwrap();
    let index_file = scratch.path().join("index");
    let index = [("GIT_INDEX_FILE", index_file.as_path())];
    std::fs::write(&file, contents).unwrap();
    let blob = git(root, &[], &["hash-object", "-w", file_arg]);
    git(root, &index, &["read-tree", branch]);
    let entry = format!("100644,{},{path}", blob.trim_end());
    git(
        root,
        &index,
        &["update-index", "--add", "--cacheinfo", &entry],
    );
    let tree = git(root, &index, &["write-tree"]);
    let old_tree = git(root, &[], &["rev-parse", &format!("{branch}^{{tree}}")]);
    let commit = git(root, &[], &["cat-file", "commit", branch]).replacen(
        &format!("tree {}\n", old_tree.trim_end()),
        &format!("tree {}\n", tree.trim_end()),
        1,
    );
    std::fs::write(&file, commit).unwrap();
    let amended = git(root, &[], &["hash-object", "-t", "commit", "-w", file_arg]);
    let amended = amended.trim_end();
    git(
        root,
        &[],
        &["update-ref", &format!("refs/heads/{branch}"), amended],
    );
    amended.to_owned()
}

/// A workspace with `w/one.txt` and then `w/two.txt` snapshotted, the
/// guard pausing its automatic snapshots, and the two snapshots' commits.
async fn snapshotted_twice(
    daemon: &TestDaemon,
    repo: &SyntheticRepo,
) -> (Workspace, PauseGuard, [String; 2]) {
    let ws = create(daemon, repo, None).await;
    let hold = daemon.handle.state().manager.scheduler().pause(id_of(&ws));
    let mut commits = [String::new(), String::new()];
    for (commit, (path, contents)) in commits
        .iter_mut()
        .zip([("w/one.txt", "one\n"), ("w/two.txt", "two\n")])
    {
        write(&ws, path, contents);
        daemon
            .client
            .snapshot_workspace(&repo.id, &ws.id, "")
            .await
            .unwrap();
        *commit = inspect(daemon, repo, &ws).await.commit_id;
    }
    (ws, hold, commits)
}

/// A Reef write, which imports git refs first: a workspace create.
async fn reefs_import(daemon: &TestDaemon, repo: &SyntheticRepo) {
    create(daemon, repo, None).await;
}

async fn on_a_deleted_branch(daemon: &TestDaemon, repo: &SyntheticRepo, commit: &str) {
    git(&repo.root, &[], &["branch", "review", commit]);
    reefs_import(daemon, repo).await;
    git(&repo.root, &[], &["branch", "-D", "review"]);
    reefs_import(daemon, repo).await;
}

async fn visible_commits(
    daemon: &TestDaemon,
    repo: &SyntheticRepo,
    change: &str,
) -> Vec<reef_api::v1::Change> {
    daemon
        .client
        .list_changes(reef_api::v1::ListChangesRequest {
            repo: repo.id.clone(),
            revset: "all()".to_owned(),
            skip_snapshot: true,
            ..reef_api::v1::ListChangesRequest::default()
        })
        .await
        .unwrap()
        .into_iter()
        .filter_map(|entry| entry.change)
        .filter(|found| found.change_id == change)
        .collect()
}

async fn assert_unchanged(
    daemon: &TestDaemon,
    repo: &SyntheticRepo,
    ws: &Workspace,
    commit: &str,
    more: &[&str],
) {
    let row = inspect(daemon, repo, ws).await;
    assert_eq!(row.change_id, ws.change_id, "the workspace's change");
    assert_eq!(row.commit_id, commit, "the workspace's commit");
    let commits = visible_commits(daemon, repo, &ws.change_id).await;
    assert_eq!(commits.len(), 1, "one visible commit: {commits:?}");
    for path in ["w/one.txt", "w/two.txt"].iter().chain(more) {
        assert!(
            Path::new(&ws.path).join(path).is_file(),
            "{path} stays on disk"
        );
        assert!(
            tree_has(&repo.root, commit, path).await,
            "{path} is in the workspace's commit"
        );
    }
    assert!(!row.divergent, "the change has not diverged");
    assert_eq!(row.attention(), Attention::Unspecified);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_clean_workspace_stays_on_its_commit_over_reefs_import_of_a_deleted_branch() {
    let (daemon, repo) = colocated_fixture().await;
    let (ws, _hold, [_, last]) = snapshotted_twice(&daemon, &repo).await;
    on_a_deleted_branch(&daemon, &repo, &last).await;

    daemon
        .client
        .snapshot_workspace(&repo.id, &ws.id, "")
        .await
        .unwrap();
    assert_unchanged(&daemon, &repo, &ws, &last, &[]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_busy_workspace_stays_on_its_change_over_reefs_import_of_a_deleted_branch() {
    let (daemon, repo) = colocated_fixture().await;
    let (ws, _hold, [_, last]) = snapshotted_twice(&daemon, &repo).await;
    write(&ws, "w/three.txt", "three\n");
    on_a_deleted_branch(&daemon, &repo, &last).await;

    daemon
        .client
        .snapshot_workspace(&repo.id, &ws.id, "")
        .await
        .unwrap();
    let now = inspect(&daemon, &repo, &ws).await.commit_id;
    assert_ne!(now, last, "the edit is snapshotted");
    assert_unchanged(&daemon, &repo, &ws, &now, &["w/three.txt"]).await;
}

/// Two workspaces, one on a change above the other's.
struct Stacked {
    /// On a change with `w/one.txt` snapshotted, then `w/two.txt`.
    lower: Workspace,
    /// On a new change on `lower`'s last snapshot, with `w/b.txt`
    /// snapshotted.
    upper: Workspace,
    /// `lower`'s two snapshots' commits.
    snapshots: [String; 2],
    /// `upper`'s commit.
    above: String,
    _holds: [PauseGuard; 2],
}

async fn stacked(daemon: &TestDaemon, repo: &SyntheticRepo) -> Stacked {
    let (lower, hold_lower, snapshots) = snapshotted_twice(daemon, repo).await;
    let upper = create(
        daemon,
        repo,
        Some(create_workspace_request::Start::NewOn(snapshots[1].clone())),
    )
    .await;
    let hold_upper = daemon
        .handle
        .state()
        .manager
        .scheduler()
        .pause(id_of(&upper));
    write(&upper, "w/b.txt", "b\n");
    daemon
        .client
        .snapshot_workspace(&repo.id, &upper.id, "")
        .await
        .unwrap();
    let above = inspect(daemon, repo, &upper).await.commit_id;
    Stacked {
        lower,
        upper,
        snapshots,
        above,
        _holds: [hold_lower, hold_upper],
    }
}

impl Stacked {
    /// Reef snapshots the upper workspace, then the lower.
    async fn snapshot(&self, daemon: &TestDaemon, repo: &SyntheticRepo) {
        for ws in [&self.upper, &self.lower] {
            daemon
                .client
                .snapshot_workspace(&repo.id, &ws.id, "")
                .await
                .unwrap();
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stacked_workspace_keeps_the_change_below_over_reefs_import_of_a_deleted_branch() {
    let (daemon, repo) = colocated_fixture().await;
    let stack = stacked(&daemon, &repo).await;
    let last = &stack.snapshots[1];
    on_a_deleted_branch(&daemon, &repo, last).await;

    stack.snapshot(&daemon, &repo).await;
    assert_unchanged(&daemon, &repo, &stack.upper, &stack.above, &["w/b.txt"]).await;
    assert_unchanged(&daemon, &repo, &stack.lower, last, &[]).await;
}

/// Another jj client's operation at the registered root, as the jj CLI
/// writes one: `edit` in a transaction on the head, the descendants of
/// what it rewrote or abandoned rebased, committed with `description` and
/// no `reef.*` attributes if it changed anything.
async fn another_client(
    repo: &SyntheticRepo,
    description: &'static str,
    edit: impl FnOnce(&mut jj_lib::repo::MutableRepo) + Send + 'static,
) {
    another_client_at(repo, None, description, edit).await;
}

/// [`another_client`], loaded at operation `at` when given instead of the
/// head, like `jj --at-op`. When operations have landed since `at`, its
/// operation is a second operation head, which the next load merges.
/// Returns its operation, if it wrote one.
async fn another_client_at(
    repo: &SyntheticRepo,
    at: Option<jj_lib::op_store::OperationId>,
    description: &'static str,
    edit: impl FnOnce(&mut jj_lib::repo::MutableRepo) + Send + 'static,
) -> Option<jj_lib::op_store::OperationId> {
    let root = repo.root.clone();
    tokio::task::spawn_blocking(move || {
        let workspace = jj_workspace(&root);
        let loader = workspace.repo_loader();
        let head = match at {
            Some(at) => {
                let op = pollster::block_on(loader.load_operation(&at)).unwrap();
                pollster::block_on(loader.load_at(&op)).unwrap()
            }
            None => pollster::block_on(loader.load_at_head(None)).unwrap(),
        };
        let mut tx = head.start_transaction();
        edit(tx.repo_mut());
        if !tx.repo().has_changes() {
            return None;
        }
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        let committed = pollster::block_on(tx.commit(description)).unwrap();
        Some(committed.op_id().clone())
    })
    .await
    .unwrap()
}

/// The jj CLI's import of git refs, which `jj` runs before every command
/// in a colocated repository: with jj's own rules, so nothing pins Reef's
/// workspaces.
async fn jj_cli_import(repo: &SyntheticRepo) {
    another_client(repo, "import git refs", import_as_the_jj_cli).await;
}

fn import_as_the_jj_cli(repo: &mut jj_lib::repo::MutableRepo) {
    let git = jj_lib::git::GitSettings::from_settings(repo.base_repo().settings()).unwrap();
    let options = jj_lib::git::GitImportOptions {
        abandon_unreachable_commits: git.abandon_unreachable_commits,
        record_synthetic_predecessors: git.record_synthetic_predecessors,
        remote_auto_track_bookmarks: std::collections::HashMap::new(),
    };
    pollster::block_on(jj_lib::git::import_refs(repo, &options)).unwrap();
}

fn commit_of(repo: &jj_lib::repo::MutableRepo, hex: &str) -> jj_lib::commit::Commit {
    let id = CommitId::try_from_hex(hex).unwrap();
    pollster::block_on(repo.store().get_commit_async(&id)).unwrap()
}

/// Who imports git refs after git moved them.
#[derive(Clone, Copy)]
enum Importer {
    Reef,
    JjCli,
}

impl Importer {
    async fn import(self, daemon: &TestDaemon, repo: &SyntheticRepo) {
        match self {
            Importer::Reef => reefs_import(daemon, repo).await,
            Importer::JjCli => jj_cli_import(repo).await,
        }
    }
}

/// [`stacked`] workspaces, `git branch review <last>` at the root and an
/// import by `importer`, then `move_branch`, `w/c.txt` written in the
/// upper workspace when `busy`, and `importer`'s import again, and Reef's
/// snapshots of both workspaces. Asserts that the upper workspace keeps
/// the lower change's files and its own, and diverges.
async fn stacked_over(
    importer: Importer,
    move_branch: impl FnOnce(&Path, &[String; 2]),
    busy: bool,
) {
    let (daemon, repo) = colocated_fixture().await;
    let stack = stacked(&daemon, &repo).await;
    git(&repo.root, &[], &["branch", "review", &stack.snapshots[1]]);
    importer.import(&daemon, &repo).await;
    move_branch(&repo.root, &stack.snapshots);
    let more: &[&str] = if busy {
        write(&stack.upper, "w/c.txt", "c\n");
        &["w/b.txt", "w/c.txt"]
    } else {
        &["w/b.txt"]
    };
    importer.import(&daemon, &repo).await;

    stack.snapshot(&daemon, &repo).await;
    assert_keeps(&daemon, &repo, &stack.upper, more).await;
    assert_keeps(&daemon, &repo, &stack.lower, &[]).await;
}

fn delete_branch(root: &Path, _: &[String; 2]) {
    git(root, &[], &["branch", "-D", "review"]);
}

fn move_branch_back(root: &Path, [first, _]: &[String; 2]) {
    git(root, &[], &["branch", "-f", "review", first]);
}

// Issue #381: the git branch on the lower workspace's last snapshot is
// deleted, and the next `jj` command at the root imports it with jj's own
// rules, which abandon that snapshot and rebase the upper workspace's
// commit off it.
#[tokio::test(flavor = "multi_thread")]
async fn a_stacked_workspace_keeps_the_change_below_over_the_jj_clis_import_of_a_deleted_branch() {
    Box::pin(stacked_over(Importer::JjCli, delete_branch, false)).await;
}

// Issue #380: the git branch on the lower workspace's last snapshot is
// moved back to its first. Reef's import records the last snapshot as
// rewritten into the first and rebases the upper workspace's commit onto
// it, without the last snapshot's file.
#[tokio::test(flavor = "multi_thread")]
async fn a_stacked_workspace_keeps_the_change_below_over_reefs_import_of_a_branch_moved_back() {
    Box::pin(stacked_over(Importer::Reef, move_branch_back, false)).await;
}

// Issue #380: the same with an edit in the upper workspace since its
// snapshot. Nothing is carried onto the rebase.
#[tokio::test(flavor = "multi_thread")]
async fn a_busy_stacked_workspace_keeps_the_change_below_over_reefs_import_of_a_branch_moved_back()
{
    Box::pin(stacked_over(Importer::Reef, move_branch_back, true)).await;
}

// Issue #380: the same, imported by the jj CLI.
#[tokio::test(flavor = "multi_thread")]
async fn a_stacked_workspace_keeps_the_change_below_over_the_jj_clis_import_of_a_branch_moved_back()
{
    Box::pin(stacked_over(Importer::JjCli, move_branch_back, false)).await;
}

/// [`stacked`] workspaces, and a git amend of the lower workspace's last
/// snapshot imported by `importer`. Asserts that the upper workspace
/// follows the amend.
async fn stacked_over_a_git_amend(importer: Importer) {
    let (daemon, repo) = colocated_fixture().await;
    let stack = stacked(&daemon, &repo).await;
    git(&repo.root, &[], &["branch", "review", &stack.snapshots[1]]);
    importer.import(&daemon, &repo).await;
    git_amend(&repo.root, "review", "w/two.txt", "amended\n");
    importer.import(&daemon, &repo).await;

    stack.snapshot(&daemon, &repo).await;
    let row = inspect(&daemon, &repo, &stack.upper).await;
    assert_ne!(row.commit_id, stack.above, "the upper workspace moved");
    for (path, contents) in [("w/two.txt", "amended\n"), ("w/b.txt", "b\n")] {
        assert_eq!(
            std::fs::read_to_string(Path::new(&stack.upper.path).join(path)).unwrap(),
            contents,
            "{path} on disk"
        );
    }
    assert!(!row.divergent, "the upper change has not diverged");
}

// A git amend of the snapshot below is a rewrite of it: the workspace
// above follows it, whoever imports.
#[tokio::test(flavor = "multi_thread")]
async fn a_stacked_workspace_follows_reefs_import_of_a_git_amend_below() {
    Box::pin(stacked_over_a_git_amend(Importer::Reef)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stacked_workspace_follows_the_jj_clis_import_of_a_git_amend_below() {
    Box::pin(stacked_over_a_git_amend(Importer::JjCli)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_first_describe_after_a_deleted_branch_describes_the_agents_change() {
    let (daemon, repo) = colocated_fixture().await;
    let (ws, _hold, [_, last]) = snapshotted_twice(&daemon, &repo).await;
    git(&repo.root, &[], &["branch", "review", &last]);
    reefs_import(&daemon, &repo).await;
    git(&repo.root, &[], &["branch", "-D", "review"]);

    daemon
        .client
        .describe_change(reef_api::v1::DescribeChangeRequest {
            workspace: ws.id.clone(),
            revision: "@".to_owned(),
            description: "described by the agent".to_owned(),
            ..reef_api::v1::DescribeChangeRequest::default()
        })
        .await
        .unwrap();
    let commits = visible_commits(&daemon, &repo, &ws.change_id).await;
    let [found] = commits.as_slice() else {
        panic!("one visible commit: {commits:?}");
    };
    assert_eq!(found.description.trim_end(), "described by the agent");
    assert_unchanged(&daemon, &repo, &ws, &found.commit_id, &[]).await;
}

/// [`on_a_reviewed_branch`], with the branch moved back to the first
/// snapshot, so the next import moves the workspace to a commit without
/// `w/two.txt`.
async fn before_a_branch_moved_back() -> (
    TestDaemon,
    SyntheticRepo,
    Workspace,
    PauseGuard,
    [String; 2],
) {
    let (daemon, repo, ws, hold, snapshots) = on_a_reviewed_branch().await;
    move_branch_back(&repo.root, &snapshots);
    (daemon, repo, ws, hold, snapshots)
}

/// A workspace snapshotted twice, `origin` an empty bare repository,
/// `main` on the commit below, and the git branch `review` on its last
/// snapshot, imported. The daemon has an identity so that it may publish.
async fn on_a_reviewed_branch() -> (
    TestDaemon,
    SyntheticRepo,
    Workspace,
    PauseGuard,
    [String; 2],
) {
    let (daemon, repo) = colocated_fixture_with(|config| {
        let identity = reef_lib::jj::settings::Identity {
            name: "Pat Example".to_owned(),
            email: "pat@example.com".to_owned(),
        };
        config.file.identity.name.clone_from(&identity.name);
        config.file.identity.email = Some(identity.email.clone());
        config.identity = identity;
    })
    .await;
    let remote = daemon.tmp.path().join("remote.git");
    git(
        &repo.root,
        &[],
        &["init", "--bare", "--quiet", remote.to_str().unwrap()],
    );
    git(
        &repo.root,
        &[],
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    let (ws, hold, [first, last]) = snapshotted_twice(&daemon, &repo).await;
    git(&repo.root, &[], &["branch", "main", &format!("{first}^")]);
    git(&repo.root, &[], &["branch", "review", &last]);
    reefs_import(&daemon, &repo).await;
    (daemon, repo, ws, hold, [first, last])
}

/// Asserts that `error` refused a write because `ws` was moved from `last`,
/// its last snapshot, to `first`, and that nothing described `first`.
async fn assert_refused_as_moved(
    daemon: &TestDaemon,
    repo: &SyntheticRepo,
    ws: &Workspace,
    error: &reef_daemon::client::ClientError,
    [first, last]: &[String; 2],
) {
    let reef_daemon::client::ClientError::Rpc {
        reason,
        metadata,
        message,
        ..
    } = error
    else {
        panic!("{error:?}");
    };
    assert_eq!(reason, "WORKING_COPY_MOVED", "{error:?}");
    assert!(!message.contains("reach the repository"), "{message}");
    assert_eq!(metadata.get("workspace_id"), Some(&ws.id));
    assert_eq!(metadata.get("previous_commit_id"), Some(last));
    assert_eq!(metadata.get("commit_id"), Some(first));
    let commits = visible_commits(daemon, repo, &ws.change_id).await;
    let earlier = commits.iter().find(|found| &found.commit_id == first);
    assert_eq!(
        earlier.map(|found| found.description.as_str()),
        Some(""),
        "the earlier snapshot is untouched: {commits:?}"
    );
}

fn describe_at(ws: &Workspace) -> reef_api::v1::DescribeChangeRequest {
    reef_api::v1::DescribeChangeRequest {
        workspace: ws.id.clone(),
        revision: "@".to_owned(),
        description: "described by the agent".to_owned(),
        ..reef_api::v1::DescribeChangeRequest::default()
    }
}

// Issue #382: the describe's own import moves the workspace back to its
// first snapshot. It refuses, and the next describe describes the commit
// with `w/two.txt`.
#[tokio::test(flavor = "multi_thread")]
async fn a_describe_whose_import_moves_its_workspace_back_describes_nothing() {
    let (daemon, repo, ws, _hold, snapshots) = before_a_branch_moved_back().await;

    let error = daemon
        .client
        .describe_change(describe_at(&ws))
        .await
        .unwrap_err();
    assert_refused_as_moved(&daemon, &repo, &ws, &error, &snapshots).await;

    let described = daemon
        .client
        .describe_change(describe_at(&ws))
        .await
        .unwrap()
        .change
        .unwrap();
    assert_eq!(described.description.trim_end(), "described by the agent");
    assert!(tree_has(&repo.root, &described.commit_id, "w/two.txt").await);
}

// Issue #382: the same for a publish, which describes first.
#[tokio::test(flavor = "multi_thread")]
async fn a_publish_whose_import_moves_its_workspace_back_describes_and_pushes_nothing() {
    let (daemon, repo, ws, _hold, snapshots) = before_a_branch_moved_back().await;

    let error = daemon
        .client
        .publish_change(reef_api::v1::PublishChangeRequest {
            workspace: ws.id.clone(),
            revision: "@".to_owned(),
            description: "published by the agent".to_owned(),
            ..reef_api::v1::PublishChangeRequest::default()
        })
        .await
        .unwrap_err();
    assert_refused_as_moved(&daemon, &repo, &ws, &error, &snapshots).await;
    let remote = daemon.tmp.path().join("remote.git");
    let branches = git(&remote, &[], &["for-each-ref", "refs/heads"]);
    assert_eq!(branches, "", "nothing was pushed");
}

// Issue #382: the same for a proposal.
#[tokio::test(flavor = "multi_thread")]
async fn a_proposal_whose_import_moves_its_workspace_back_proposes_nothing() {
    let (daemon, repo, ws, _hold, snapshots) = before_a_branch_moved_back().await;

    let error = daemon
        .client
        .transition_change(reef_api::v1::TransitionChangeRequest {
            workspace: ws.id.clone(),
            revision: "@".to_owned(),
            to: reef_api::v1::LifecycleState::Proposed.into(),
            ..reef_api::v1::TransitionChangeRequest::default()
        })
        .await
        .unwrap_err();
    assert_refused_as_moved(&daemon, &repo, &ws, &error, &snapshots).await;
    let commits = visible_commits(&daemon, &repo, &ws.change_id).await;
    for found in &commits {
        let state = found
            .lifecycle
            .as_ref()
            .map(reef_api::v1::ChangeLifecycle::state);
        assert_eq!(
            state,
            Some(reef_api::v1::LifecycleState::Draft),
            "{commits:?}"
        );
    }
}

// Issue #382: the same for a workspace stacked above the change whose
// branch moved back. The import rebases it onto the earlier snapshot, a
// move its next snapshot does not follow (#380), so its describe refuses.
#[tokio::test(flavor = "multi_thread")]
async fn a_describe_whose_import_moves_the_change_below_back_describes_nothing() {
    let (daemon, repo) = colocated_fixture().await;
    let stack = stacked(&daemon, &repo).await;
    git(&repo.root, &[], &["branch", "review", &stack.snapshots[1]]);
    reefs_import(&daemon, &repo).await;
    git(
        &repo.root,
        &[],
        &["branch", "-f", "review", &stack.snapshots[0]],
    );

    let error = daemon
        .client
        .describe_change(describe_at(&stack.upper))
        .await
        .unwrap_err();
    let reef_daemon::client::ClientError::Rpc {
        reason, metadata, ..
    } = &error
    else {
        panic!("{error:?}");
    };
    assert_eq!(reason, "WORKING_COPY_MOVED", "{error:?}");
    assert_eq!(metadata.get("workspace_id"), Some(&stack.upper.id));
    assert_eq!(metadata.get("previous_commit_id"), Some(&stack.above));
}

// Issue #382: an edit snapshots the workspace after its import, so it
// needs no refusal: it edits the commit that holds the later files.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_whose_import_moves_its_workspace_back_edits_the_agents_latest_snapshot() {
    let (daemon, repo, ws, _hold, [first, _]) = before_a_branch_moved_back().await;

    let edited = daemon
        .client
        .edit_files(reef_api::v1::EditFilesRequest {
            workspace: ws.id.clone(),
            target: Some(reef_api::v1::edit_files_request::Target::Revision(
                "@".to_owned(),
            )),
            edits: vec![reef_api::v1::FileEdit {
                path: "w/three.txt".to_owned(),
                action: Some(reef_api::v1::file_edit::Action::Content(
                    b"three\n".to_vec(),
                )),
                executable: None,
            }],
            ..reef_api::v1::EditFilesRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap();
    assert_ne!(edited.commit_id, first);
    for path in ["w/two.txt", "w/three.txt"] {
        assert!(
            tree_has(&repo.root, &edited.commit_id, path).await,
            "{path}"
        );
    }
}

// Issue #382: a git amend of the workspace's snapshot is a rewrite of it,
// which the workspace follows (#368), so a describe whose import brings it
// in describes the amended commit without a refusal.
#[tokio::test(flavor = "multi_thread")]
async fn a_describe_whose_import_brings_in_a_git_amend_describes_the_amended_commit() {
    let (daemon, repo) = colocated_fixture().await;
    let (ws, _hold, [_, last]) = snapshotted_twice(&daemon, &repo).await;
    git(&repo.root, &[], &["branch", "review", &last]);
    reefs_import(&daemon, &repo).await;
    git_amend(&repo.root, "review", "w/two.txt", "amended\n");

    let described = daemon
        .client
        .describe_change(describe_at(&ws))
        .await
        .unwrap()
        .change
        .unwrap();
    assert_eq!(described.description.trim_end(), "described by the agent");
    let commits = visible_commits(&daemon, &repo, &ws.change_id).await;
    let [only] = commits.as_slice() else {
        panic!("one visible commit: {commits:?}");
    };
    assert_eq!(only.commit_id, described.commit_id);
}

/// A describe of `@` that has snapshotted `ws` and not yet reached the
/// repository thread: `importer` then imports the branch moved back.
async fn describe_after_the_move(importer: Importer) {
    let (daemon, repo, ws, _hold, snapshots) = on_a_reviewed_branch().await;
    let manager = std::sync::Arc::clone(&daemon.handle.state().manager);
    let held = manager.scheduler().hold_reads().await;
    let describe = tokio::spawn({
        let (client, request) = (daemon.client.clone(), describe_at(&ws));
        async move { client.describe_change(request).await }
    });
    wait_for(
        Duration::from_secs(30),
        "the describe's snapshot",
        || async { manager.scheduler().held_reads() == 1 },
    )
    .await;
    move_branch_back(&repo.root, &snapshots);
    importer.import(&daemon, &repo).await;
    drop(held);

    let error = describe.await.unwrap().unwrap_err();
    assert_refused_as_moved(&daemon, &repo, &ws, &error, &snapshots).await;
}

// Issue #569, case 1: another request's import moves the workspace back
// between the describe's snapshot and its own import, which then changes
// nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_describe_after_another_requests_import_moved_its_workspace_back_describes_nothing() {
    describe_after_the_move(Importer::Reef).await;
}

// Issue #569: the same when a `jj` command at the root imports in between.
#[tokio::test(flavor = "multi_thread")]
async fn a_describe_after_the_jj_clis_import_moved_its_workspace_back_describes_nothing() {
    describe_after_the_move(Importer::JjCli).await;
}

// Issue #569: the same when the move lands after the describe's plan and
// before its write, while the write waits for the workspace's scan lock.
#[tokio::test(flavor = "multi_thread")]
async fn a_describe_whose_workspace_moves_back_while_it_waits_to_write_describes_nothing() {
    let (daemon, repo, ws, paused, snapshots) = on_a_reviewed_branch().await;
    drop(paused);
    let manager = std::sync::Arc::clone(&daemon.handle.state().manager);
    let entry = manager.entry(id_of(&ws)).unwrap();
    let reads = manager.scheduler().hold_reads().await;
    let describe = tokio::spawn({
        let (client, request) = (daemon.client.clone(), describe_at(&ws));
        async move { client.describe_change(request).await }
    });
    wait_for(
        Duration::from_secs(30),
        "the describe's snapshot",
        || async { manager.scheduler().held_reads() == 1 },
    )
    .await;
    let scan = entry.scan_lock.lock().await;
    drop(reads);
    wait_for(Duration::from_secs(30), "the describe's plan", || async {
        manager.scheduler().is_paused(id_of(&ws))
    })
    .await;
    move_branch_back(&repo.root, &snapshots);
    jj_cli_import(&repo).await;
    drop(scan);

    let error = describe.await.unwrap().unwrap_err();
    assert_refused_as_moved(&daemon, &repo, &ws, &error, &snapshots).await;
}

// Issue #569, case 2: a describe by change id takes no snapshot, so after
// another request's import moved the workspace back the change id names
// the earlier snapshot.
#[tokio::test(flavor = "multi_thread")]
async fn a_describe_by_change_id_of_a_workspace_moved_back_describes_nothing() {
    let (daemon, repo, ws, _hold, snapshots) = before_a_branch_moved_back().await;
    reefs_import(&daemon, &repo).await;

    let error = daemon
        .client
        .describe_change(reef_api::v1::DescribeChangeRequest {
            revision: ws.change_id.clone(),
            ..describe_at(&ws)
        })
        .await
        .unwrap_err();
    assert_refused_as_moved(&daemon, &repo, &ws, &error, &snapshots).await;
}

// Issue #569, case 2: the same sent from the repository, naming no
// workspace.
#[tokio::test(flavor = "multi_thread")]
async fn a_describe_from_the_repository_of_a_workspace_moved_back_describes_nothing() {
    let (daemon, repo, ws, _hold, snapshots) = before_a_branch_moved_back().await;
    reefs_import(&daemon, &repo).await;

    let error = daemon
        .client
        .describe_change(reef_api::v1::DescribeChangeRequest {
            repo: repo.id.clone(),
            workspace: String::new(),
            revision: ws.change_id.clone(),
            ..describe_at(&ws)
        })
        .await
        .unwrap_err();
    assert_refused_as_moved(&daemon, &repo, &ws, &error, &snapshots).await;
}

// Issue #569, case 2: a proposal of `@` with `skip_snapshot` takes no
// snapshot either.
#[tokio::test(flavor = "multi_thread")]
async fn a_proposal_without_a_snapshot_of_a_workspace_moved_back_proposes_nothing() {
    let (daemon, repo, ws, _hold, snapshots) = before_a_branch_moved_back().await;
    reefs_import(&daemon, &repo).await;

    let error = daemon
        .client
        .transition_change(reef_api::v1::TransitionChangeRequest {
            workspace: ws.id.clone(),
            revision: "@".to_owned(),
            to: reef_api::v1::LifecycleState::Proposed.into(),
            skip_snapshot: true,
            ..reef_api::v1::TransitionChangeRequest::default()
        })
        .await
        .unwrap_err();
    assert_refused_as_moved(&daemon, &repo, &ws, &error, &snapshots).await;
}

// Issue #569: a write for another change, sent from a workspace that an
// import moved back, acts on a commit that workspace is not on.
#[tokio::test(flavor = "multi_thread")]
async fn a_describe_of_another_change_from_a_workspace_moved_back_describes_it() {
    let (daemon, repo, ws, _hold, snapshots) = on_a_reviewed_branch().await;
    let other = create(&daemon, &repo, None).await;
    move_branch_back(&repo.root, &snapshots);

    let described = daemon
        .client
        .describe_change(reef_api::v1::DescribeChangeRequest {
            revision: other.change_id.clone(),
            ..describe_at(&ws)
        })
        .await
        .unwrap()
        .change
        .unwrap();
    assert_eq!(described.change_id, other.change_id);
    assert_eq!(described.description.trim_end(), "described by the agent");
}

// Issue #569: a write by change id follows a git amend of the workspace's
// snapshot, as the workspace's next snapshot does (#368).
#[tokio::test(flavor = "multi_thread")]
async fn a_describe_by_change_id_after_a_git_amend_describes_the_amended_commit() {
    let (daemon, repo) = colocated_fixture().await;
    let (ws, _hold, [_, last]) = snapshotted_twice(&daemon, &repo).await;
    git(&repo.root, &[], &["branch", "review", &last]);
    reefs_import(&daemon, &repo).await;
    git_amend(&repo.root, "review", "w/two.txt", "amended\n");
    reefs_import(&daemon, &repo).await;

    let described = daemon
        .client
        .describe_change(reef_api::v1::DescribeChangeRequest {
            revision: ws.change_id.clone(),
            ..describe_at(&ws)
        })
        .await
        .unwrap()
        .change
        .unwrap();
    assert_eq!(described.description.trim_end(), "described by the agent");
    let commits = visible_commits(&daemon, &repo, &ws.change_id).await;
    let [only] = commits.as_slice() else {
        panic!("one visible commit: {commits:?}");
    };
    assert_eq!(only.commit_id, described.commit_id);
}

// Issue #569: a branch moved back to a commit with the workspace's files,
// here the snapshot before a describe, moves the workspace to a commit
// that holds them. A write on it is not refused, and the next snapshot
// stays on it.
#[tokio::test(flavor = "multi_thread")]
async fn a_describe_by_change_id_of_a_workspace_moved_back_to_the_same_files_describes_it() {
    let (daemon, repo) = colocated_fixture().await;
    let ws = create(&daemon, &repo, None).await;
    let _hold = daemon.handle.state().manager.scheduler().pause(id_of(&ws));
    write(&ws, "w/one.txt", "one\n");
    daemon
        .client
        .snapshot_workspace(&repo.id, &ws.id, "")
        .await
        .unwrap();
    let snapshot = inspect(&daemon, &repo, &ws).await.commit_id;
    let described = daemon
        .client
        .describe_change(describe_at(&ws))
        .await
        .unwrap()
        .change
        .unwrap();
    git(&repo.root, &[], &["branch", "review", &described.commit_id]);
    reefs_import(&daemon, &repo).await;
    git(&repo.root, &[], &["branch", "-f", "review", &snapshot]);
    reefs_import(&daemon, &repo).await;
    let now =
        reef_lib::jj::view_wc_commit(open(&repo.root).await.head(), &format!("reef-{}", ws.id));
    assert_eq!(
        now.as_ref().map(CommitIdHex::as_str),
        Some(snapshot.as_str()),
        "the import moved the workspace back to its snapshot"
    );

    let again = daemon
        .client
        .describe_change(reef_api::v1::DescribeChangeRequest {
            revision: ws.change_id.clone(),
            description: "described again".to_owned(),
            ..describe_at(&ws)
        })
        .await
        .unwrap()
        .change
        .unwrap();
    assert_eq!(again.description.trim_end(), "described again");
    assert!(tree_has(&repo.root, &again.commit_id, "w/one.txt").await);
    daemon
        .client
        .snapshot_workspace(&repo.id, &ws.id, "")
        .await
        .unwrap();
    let row = inspect(&daemon, &repo, &ws).await;
    assert_eq!(row.commit_id, again.commit_id);
    assert!(!row.divergent, "the change has not diverged");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_of_a_change_left_divergent_names_a_command_listing_its_commits() {
    let (daemon, repo, ws, _hold, _) = before_a_branch_moved_back().await;
    reefs_import(&daemon, &repo).await;
    daemon
        .client
        .snapshot_workspace(&repo.id, &ws.id, "")
        .await
        .unwrap();
    assert!(inspect(&daemon, &repo, &ws).await.divergent);
    let ahead = git(
        &repo.root,
        &[],
        &["commit-tree", "main^{tree}", "-p", "main", "-m", "ahead"],
    );
    git(&repo.root, &[], &["branch", "ahead", ahead.trim()]);

    let client = &daemon.client;
    let refusals = [
        client
            .transition_change(reef_api::v1::TransitionChangeRequest {
                workspace: ws.id.clone(),
                revision: "@".to_owned(),
                to: reef_api::v1::LifecycleState::Proposed.into(),
                ..reef_api::v1::TransitionChangeRequest::default()
            })
            .await
            .map(drop),
        client
            .publish_change(reef_api::v1::PublishChangeRequest {
                workspace: ws.id.clone(),
                revision: "@".to_owned(),
                description: "published".to_owned(),
                ..reef_api::v1::PublishChangeRequest::default()
            })
            .await
            .map(drop),
        client
            .rebase_change(reef_api::v1::RebaseChangeRequest {
                workspace: ws.id.clone(),
                revision: "@".to_owned(),
                onto: "ahead".to_owned(),
                skip_fetch: true,
                ..reef_api::v1::RebaseChangeRequest::default()
            })
            .await
            .map(drop),
    ];
    for (write, refusal) in ["propose", "publish", "rebase"].iter().zip(refusals) {
        let error = refusal.expect_err(write);
        let reef_daemon::client::ClientError::Rpc { reason, .. } = &error else {
            panic!("{error:?}");
        };
        assert_eq!(reason, "CHANGE_DIVERGENT", "{error:?}");
        let next = error.advice().map(|advice| advice.next).unwrap_or_default();
        let ["reef", "log", "-r", revset] = next.iter().map(String::as_str).collect::<Vec<_>>()[..]
        else {
            panic!("a `reef log -r`: {error:?}");
        };
        let listed = client
            .list_changes(reef_api::v1::ListChangesRequest {
                workspace: ws.id.clone(),
                revset: revset.to_owned(),
                skip_snapshot: true,
                ..reef_api::v1::ListChangesRequest::default()
            })
            .await
            .unwrap_or_else(|error| panic!("`reef log -r {revset}` runs: {error:?}"));
        let commits: BTreeSet<_> = listed
            .iter()
            .filter_map(|entry| entry.change.as_ref())
            .filter(|change| change.change_id == ws.change_id)
            .map(|change| change.commit_id.clone())
            .collect();
        assert_eq!(commits.len(), 2, "both commits of the change: {listed:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rebase_whose_workspace_moves_back_after_its_snapshots_rebases_nothing() {
    let (daemon, repo, ws, _hold, snapshots) = on_a_reviewed_branch().await;
    let ahead = git(
        &repo.root,
        &[],
        &["commit-tree", "main^{tree}", "-p", "main", "-m", "ahead"],
    );
    git(&repo.root, &[], &["branch", "ahead", ahead.trim()]);
    let manager = std::sync::Arc::clone(&daemon.handle.state().manager);
    let held = manager.scheduler().hold_writes().await;
    let rebase = tokio::spawn({
        let client = daemon.client.clone();
        let request = reef_api::v1::RebaseChangeRequest {
            workspace: ws.id.clone(),
            revision: "@".to_owned(),
            onto: "ahead".to_owned(),
            skip_fetch: true,
            ..reef_api::v1::RebaseChangeRequest::default()
        };
        async move { client.rebase_change(request).await }
    });
    wait_for(
        Duration::from_secs(30),
        "the rebase's snapshots",
        || async { manager.scheduler().held_writes() == 1 },
    )
    .await;
    move_branch_back(&repo.root, &snapshots);
    jj_cli_import(&repo).await;
    drop(held);

    let error = rebase.await.unwrap().unwrap_err();
    assert_refused_as_moved(&daemon, &repo, &ws, &error, &snapshots).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_create_or_move_onto_the_change_of_a_workspace_moved_back_does_nothing() {
    let (daemon, repo, ws, _hold, snapshots) = before_a_branch_moved_back().await;
    reefs_import(&daemon, &repo).await;
    let count = || {
        daemon
            .handle
            .state()
            .manager
            .list(None, &[], None)
            .unwrap()
            .len()
    };
    let before = count();

    for start in [
        create_workspace_request::Start::Change(ws.change_id.clone()),
        create_workspace_request::Start::NewOn(ws.change_id.clone()),
    ] {
        let error = daemon
            .client
            .create_workspace(CreateWorkspaceRequest {
                repo: repo.id.clone(),
                start: Some(start),
                owner: OWNER.to_owned(),
                ..CreateWorkspaceRequest::default()
            })
            .await
            .unwrap_err();
        assert_refused_as_moved(&daemon, &repo, &ws, &error, &snapshots).await;
    }
    assert_eq!(count(), before, "no workspace was created");

    let other = create(&daemon, &repo, None).await;
    let error = daemon
        .client
        .move_workspace(reef_api::v1::MoveWorkspaceRequest {
            workspace: other.id.clone(),
            target: Some(reef_api::v1::move_workspace_request::Target::NewOn(
                ws.change_id.clone(),
            )),
            ..reef_api::v1::MoveWorkspaceRequest::default()
        })
        .await
        .unwrap_err();
    assert_refused_as_moved(&daemon, &repo, &ws, &error, &snapshots).await;
    assert_eq!(
        inspect(&daemon, &repo, &other).await.commit_id,
        other.commit_id
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_comment_on_a_workspace_moved_back_comments_nothing() {
    let (daemon, repo, ws, _hold, snapshots) = before_a_branch_moved_back().await;
    reefs_import(&daemon, &repo).await;

    for (workspace, revision) in [(ws.id.clone(), "@"), (String::new(), ws.change_id.as_str())] {
        let error = daemon
            .client
            .create_comment(reef_api::v1::CreateCommentRequest {
                repo: repo.id.clone(),
                workspace,
                revision: revision.to_owned(),
                kind: reef_api::v1::CommentKind::Note.into(),
                text: "looks fine".to_owned(),
                skip_snapshot: true,
                ..reef_api::v1::CreateCommentRequest::default()
            })
            .await
            .unwrap_err();
        assert_refused_as_moved(&daemon, &repo, &ws, &error, &snapshots).await;
    }
}

// #577 review: a comment that names its expected commit is about that
// commit, so the move does not refuse it. One that names the snapshot the
// move left behind is a mismatch, as before the move check.
#[tokio::test(flavor = "multi_thread")]
async fn a_comment_naming_its_commit_on_a_workspace_moved_back_is_anchored_there() {
    let (daemon, repo, ws, _hold, [first, last]) = before_a_branch_moved_back().await;
    reefs_import(&daemon, &repo).await;
    let comment = |expected: &str| reef_api::v1::CreateCommentRequest {
        repo: repo.id.clone(),
        workspace: ws.id.clone(),
        revision: "@".to_owned(),
        expected_commit_id: expected.to_owned(),
        kind: reef_api::v1::CommentKind::Note.into(),
        text: "looks fine".to_owned(),
        skip_snapshot: true,
        ..reef_api::v1::CreateCommentRequest::default()
    };

    let error = daemon
        .client
        .create_comment(comment(&last))
        .await
        .unwrap_err();
    let reef_daemon::client::ClientError::Rpc { reason, .. } = &error else {
        panic!("{error:?}");
    };
    assert_eq!(reason, "EXPECTED_COMMIT_MISMATCH", "{error:?}");

    let written = daemon
        .client
        .create_comment(comment(&first))
        .await
        .unwrap()
        .comment
        .unwrap();
    assert_eq!(written.commit_id, first);
}

async fn evaluate(
    daemon: &TestDaemon,
    repo: &SyntheticRepo,
    commit: &str,
) -> Result<reef_api::v1::EvaluatePolicyResponse, reef_daemon::client::ClientError> {
    daemon
        .client
        .evaluate_policy(reef_api::v1::EvaluatePolicyRequest {
            repo: repo.id.clone(),
            revision: commit.to_owned(),
            stack: true,
            skip_snapshot: true,
            ..reef_api::v1::EvaluatePolicyRequest::default()
        })
        .await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_check_that_reads_on_from_the_last_one_refuses_another_clients_move() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let scheduler = daemon.handle.state().manager.scheduler();
        let a = create(&daemon, &repo, None).await;
        let _hold_a = scheduler.pause(id_of(&a));
        write(&a, "first.txt", "first\n");
        let first = daemon
            .client
            .snapshot_workspace(&repo.id, &a.id, "")
            .await
            .unwrap();
        let start = create_workspace_request::Start::Change(a.change_id.clone());
        let b = create(&daemon, &repo, Some(start)).await;
        let _hold_b = scheduler.pause(id_of(&b));
        assert_eq!(b.commit_id, first.commit_id);
        let [below] = parents_of(&repo.root, &b.commit_id)
            .await
            .try_into()
            .unwrap();
        let main = CommitId::try_from_hex(&below).unwrap();
        another_client(&repo, "point main below the change", move |repo| {
            let target = jj_lib::op_store::RefTarget::normal(main);
            repo.set_local_bookmark_target(jj_lib::ref_name::RefName::new("main"), target);
        })
        .await;
        for n in 0..3 {
            write(&a, &format!("from-a-{n}.txt"), "a\n");
            let snapshot = daemon
                .client
                .snapshot_workspace(&repo.id, &a.id, "")
                .await
                .unwrap();
            evaluate(&daemon, &repo, &snapshot.commit_id)
                .await
                .unwrap_or_else(|error| panic!("snapshot {n} of a: {error:?}"));
        }

        let name = format!("reef-{}", b.id);
        let checked_out = jj_lib::ref_name::WorkspaceNameBuf::from(name.as_str());
        another_client(&repo, "check out main", move |repo| {
            let main = commit_of(repo, &below);
            pollster::block_on(repo.check_out(checked_out, &main)).unwrap();
        })
        .await;
        let moved = reef_lib::jj::view_wc_commit(open(&repo.root).await.head(), &name).unwrap();
        assert!(!tree_has(&repo.root, moved.as_str(), "first.txt").await);

        let error = evaluate(&daemon, &repo, moved.as_str()).await.unwrap_err();
        let reef_daemon::client::ClientError::Rpc {
            reason, metadata, ..
        } = &error
        else {
            panic!("{error:?}");
        };
        assert_eq!(reason, "WORKING_COPY_MOVED", "{error:?}");
        assert_eq!(metadata.get("workspace_id"), Some(&b.id));
        assert_eq!(metadata.get("commit_id"), Some(&moved.to_string()));
    }
}

/// Asserts that `ws`'s files `w/one.txt` and `w/two.txt`, and any `more`,
/// are on disk and in its commit, which is marked divergent.
async fn assert_keeps(daemon: &TestDaemon, repo: &SyntheticRepo, ws: &Workspace, more: &[&str]) {
    let row = inspect(daemon, repo, ws).await;
    for path in ["w/one.txt", "w/two.txt"].iter().chain(more) {
        assert!(
            Path::new(&ws.path).join(path).is_file(),
            "{path} stays on disk"
        );
        assert!(
            tree_has(&repo.root, &row.commit_id, path).await,
            "{path} is in the workspace's commit"
        );
    }
    assert!(row.divergent, "the change says it diverged");
    assert_eq!(row.attention(), Attention::Divergent);
}

/// `git branch review <last>` at the root, Reef's import, `git branch -f
/// review <first>`, with `w/three.txt` written first when `busy`, and
/// Reef's import again. Asserts that the import moved `ws` to `first`.
async fn on_a_branch_moved_back(busy: bool) {
    let (daemon, repo) = colocated_fixture().await;
    let (ws, _hold, [first, last]) = snapshotted_twice(&daemon, &repo).await;
    git(&repo.root, &[], &["branch", "review", &last]);
    reefs_import(&daemon, &repo).await;
    git(&repo.root, &[], &["branch", "-f", "review", &first]);
    let more: &[&str] = if busy {
        write(&ws, "w/three.txt", "three\n");
        &["w/three.txt"]
    } else {
        &[]
    };
    reefs_import(&daemon, &repo).await;
    let now =
        reef_lib::jj::view_wc_commit(open(&repo.root).await.head(), &format!("reef-{}", ws.id));
    assert_eq!(
        now.as_ref().map(CommitIdHex::as_str),
        Some(first.as_str()),
        "the import moved the workspace back to its first snapshot"
    );

    daemon
        .client
        .snapshot_workspace(&repo.id, &ws.id, "")
        .await
        .unwrap();
    assert_keeps(&daemon, &repo, &ws, more).await;
}

// Issue #368 (review): someone moves, with git, a branch on the agent's
// last snapshot back to the snapshot before it. Reef's import records the
// last snapshot as rewritten into the earlier one, which it did not make
// from the last: the workspace keeps the last snapshot's files.
#[tokio::test(flavor = "multi_thread")]
async fn a_clean_workspace_keeps_its_files_over_reefs_import_of_a_branch_moved_back() {
    on_a_branch_moved_back(false).await;
}

// Issue #368 (review): the same with an edit since the last snapshot.
// Nothing is carried onto the earlier snapshot.
#[tokio::test(flavor = "multi_thread")]
async fn a_busy_workspace_keeps_its_files_over_reefs_import_of_a_branch_moved_back() {
    on_a_branch_moved_back(true).await;
}

// Issue #368: someone amends, with git, a branch on the agent's last
// snapshot. Reef's import records the amended commit as a rewrite of the
// snapshot's, so the clean workspace follows it onto disk.
#[tokio::test(flavor = "multi_thread")]
async fn a_clean_workspace_follows_a_git_amend_of_its_snapshot() {
    let (daemon, repo) = colocated_fixture().await;
    let (ws, _hold, [_, last]) = snapshotted_twice(&daemon, &repo).await;
    git(&repo.root, &[], &["branch", "review", &last]);
    reefs_import(&daemon, &repo).await;
    let amended = git_amend(&repo.root, "review", "w/two.txt", "amended\n");
    reefs_import(&daemon, &repo).await;

    daemon
        .client
        .snapshot_workspace(&repo.id, &ws.id, "")
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(Path::new(&ws.path).join("w/two.txt")).unwrap(),
        "amended\n",
        "the amend is checked out"
    );
    let row = inspect(&daemon, &repo, &ws).await;
    assert_eq!(
        row.commit_id, amended,
        "the workspace is on the amended commit"
    );
    assert!(!row.divergent, "and has not diverged");
}

// Issue #368 (review): the same with an edit since the last snapshot. The
// edit is carried onto the amended commit.
#[tokio::test(flavor = "multi_thread")]
async fn a_busy_workspace_carries_its_edit_over_a_git_amend_of_its_snapshot() {
    let (daemon, repo) = colocated_fixture().await;
    let (ws, _hold, [_, last]) = snapshotted_twice(&daemon, &repo).await;
    git(&repo.root, &[], &["branch", "review", &last]);
    reefs_import(&daemon, &repo).await;
    write(&ws, "w/three.txt", "three\n");
    git_amend(&repo.root, "review", "w/two.txt", "amended\n");
    reefs_import(&daemon, &repo).await;

    daemon
        .client
        .snapshot_workspace(&repo.id, &ws.id, "")
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(Path::new(&ws.path).join("w/two.txt")).unwrap(),
        "amended\n",
        "the amend is checked out"
    );
    let row = inspect(&daemon, &repo, &ws).await;
    assert!(
        tree_has(&repo.root, &row.commit_id, "w/three.txt").await,
        "the edit is in the workspace's commit"
    );
    assert!(!row.divergent, "and the change has not diverged");
}

// Another client's `jj rebase -r` of the upper workspace's own commit onto
// the lower change's parent is a decision about that commit: the upper
// workspace follows it, and the lower change's files leave its disk.
#[tokio::test(flavor = "multi_thread")]
async fn a_stacked_workspace_follows_another_clients_rebase_of_its_change() {
    let (daemon, repo) = colocated_fixture().await;
    let stack = stacked(&daemon, &repo).await;
    let above = stack.above.clone();
    another_client(&repo, "rebase commit", move |repo| {
        let commit = commit_of(repo, &above);
        let below = commit_of(repo, &commit.parent_ids()[0].hex());
        let base = below.parent_ids().to_vec();
        pollster::block_on(jj_lib::rewrite::rebase_commit(repo, commit, base)).unwrap();
    })
    .await;

    stack.snapshot(&daemon, &repo).await;
    let row = inspect(&daemon, &repo, &stack.upper).await;
    assert_ne!(row.commit_id, stack.above, "the upper workspace moved");
    let upper = Path::new(&stack.upper.path);
    assert!(upper.join("w/b.txt").is_file(), "its own file stays");
    assert!(
        !upper.join("w/two.txt").exists(),
        "the lower change's files left with the rebase"
    );
    assert!(!row.divergent, "and the change has not diverged");
}

/// [`stacked`] workspaces reordered by another client, so that the upper
/// workspace's commit sits on the lower change's parent and the lower
/// change's last snapshot on it: `jj rebase -r <above> -B <last>` when
/// `upper_moves`, else `jj rebase -r <last> -A <above>`. Both write the
/// same commits and predecessor records, so Reef cannot tell a decision about the upper
/// commit from the lower change taken out from under it (ADR 0092). Asserts
/// that the upper workspace keeps every file and diverges.
async fn reordered(upper_moves: bool) {
    let (daemon, repo) = colocated_fixture().await;
    let stack = stacked(&daemon, &repo).await;
    let (above, last) = (stack.above.clone(), stack.snapshots[1].clone());
    another_client(&repo, "rebase commit", move |repo| {
        let below = commit_of(repo, &last);
        let above = CommitId::try_from_hex(&above).unwrap();
        let location = if upper_moves {
            jj_lib::rewrite::MoveCommitsLocation {
                new_parent_ids: below.parent_ids().to_vec(),
                new_child_ids: vec![below.id().clone()],
                target: jj_lib::rewrite::MoveCommitsTarget::Commits(vec![above]),
            }
        } else {
            jj_lib::rewrite::MoveCommitsLocation {
                new_parent_ids: vec![above],
                new_child_ids: vec![],
                target: jj_lib::rewrite::MoveCommitsTarget::Commits(vec![below.id().clone()]),
            }
        };
        let options = jj_lib::rewrite::RebaseOptions::default();
        pollster::block_on(jj_lib::rewrite::move_commits(repo, &location, &options)).unwrap();
    })
    .await;

    stack.snapshot(&daemon, &repo).await;
    assert_keeps(&daemon, &repo, &stack.upper, &["w/b.txt"]).await;
}

// #388 review, F1: another client's `jj rebase -r` of the upper
// workspace's own commit before the lower change's last snapshot. Its old
// parent is rewritten, not left visible, so the user chose divergence over
// following: the upper workspace keeps the lower change's files.
#[tokio::test(flavor = "multi_thread")]
async fn a_stacked_workspace_diverges_over_another_clients_rebase_of_its_change_before_the_change_below()
 {
    Box::pin(reordered(true)).await;
}

// #388 review, F1: the same graph from the other direction, another
// client's `jj rebase -r` of the lower change's last snapshot after the
// upper workspace's commit.
#[tokio::test(flavor = "multi_thread")]
async fn a_stacked_workspace_diverges_over_another_clients_rebase_of_the_change_below_after_its_change()
 {
    Box::pin(reordered(false)).await;
}

// Another client's `jj abandon` of the lower workspace's last snapshot
// rebases the upper workspace's commit off it. That is no decision about
// the upper commit: it keeps the lower change's files and diverges.
#[tokio::test(flavor = "multi_thread")]
async fn a_stacked_workspace_keeps_the_change_below_over_another_clients_abandon_of_it() {
    let (daemon, repo) = colocated_fixture().await;
    let stack = stacked(&daemon, &repo).await;
    let last = stack.snapshots[1].clone();
    another_client(&repo, "abandon commit", move |repo| {
        let commit = commit_of(repo, &last);
        repo.record_abandoned_commit(&commit);
    })
    .await;

    stack.snapshot(&daemon, &repo).await;
    assert_keeps(&daemon, &repo, &stack.upper, &["w/b.txt"]).await;
    assert_keeps(&daemon, &repo, &stack.lower, &[]).await;
}

/// The registered root's head operation, as a jj client would load it.
async fn head_op(repo: &SyntheticRepo) -> jj_lib::op_store::OperationId {
    let root = repo.root.clone();
    tokio::task::spawn_blocking(move || {
        let workspace = jj_workspace(&root);
        let head = pollster::block_on(workspace.repo_loader().load_at_head(None)).unwrap();
        head.op_id().clone()
    })
    .await
    .unwrap()
}

/// [`stacked`] workspaces with `git branch review <last>` imported by the
/// jj CLI. A jj client loads the head; Reef then snapshots `w/c.txt` in the
/// upper workspace, `move_branch` runs at the root, and the client commits
/// `edit` as a second operation head. The next load merges the two heads,
/// and the merge rebases the upper snapshot over what `edit` did below it.
/// Returns the stack and the client's operation.
async fn stacked_beside_a_client(
    daemon: &TestDaemon,
    repo: &SyntheticRepo,
    move_branch: fn(&Path, &[String; 2]),
    description: &'static str,
    edit: impl FnOnce(&mut jj_lib::repo::MutableRepo, &[String; 2]) + Send + 'static,
) -> (Stacked, jj_lib::op_store::OperationId) {
    let stack = stacked(daemon, repo).await;
    git(&repo.root, &[], &["branch", "review", &stack.snapshots[1]]);
    jj_cli_import(repo).await;
    let loaded = head_op(repo).await;
    write(&stack.upper, "w/c.txt", "c\n");
    daemon
        .client
        .snapshot_workspace(&repo.id, &stack.upper.id, "")
        .await
        .unwrap();
    move_branch(&repo.root, &stack.snapshots);
    let snapshots = stack.snapshots.clone();
    let client = another_client_at(repo, Some(loaded), description, move |repo| {
        edit(repo, &snapshots);
    })
    .await;
    (stack, client.unwrap())
}

fn abandon_last(repo: &mut jj_lib::repo::MutableRepo, [_, last]: &[String; 2]) {
    let commit = commit_of(repo, last);
    repo.record_abandoned_commit(&commit);
}

fn import_refs(repo: &mut jj_lib::repo::MutableRepo, _: &[String; 2]) {
    import_as_the_jj_cli(repo);
}

fn keep_branch(_: &Path, _: &[String; 2]) {}

fn amend_branch(root: &Path, _: &[String; 2]) {
    git_amend(root, "review", "w/two.txt", "amended\n");
}

/// `jj op revert` of the operation that put the lower workspace on its
/// last snapshot, as the jj CLI writes one: that operation's parent merged
/// over it. The operation is the first, walking back from the loaded
/// operation, whose parent has no workspace on `last`.
fn revert_last(repo: &mut jj_lib::repo::MutableRepo, [_, last]: &[String; 2]) {
    let last = CommitId::try_from_hex(last).unwrap();
    let loader = repo.base_repo().loader().clone();
    let mut op = repo.base_repo().operation().clone();
    let before = loop {
        let parent = pollster::block_on(loader.load_operation(&op.parent_ids()[0])).unwrap();
        let at = pollster::block_on(loader.load_at(&parent)).unwrap();
        if !at.view().wc_commit_ids().values().any(|id| id == &last) {
            break at;
        }
        op = parent;
    };
    assert_eq!(op.parent_ids().len(), 1, "jj op revert refuses a merge");
    let at = pollster::block_on(loader.load_at(&op)).unwrap();
    pollster::block_on(repo.merge(&at, &before)).unwrap();
}

/// `jj rebase -r <last> -d 'root()'`: the lower workspace's last snapshot
/// moved onto the root commit, and its children rebased onto its parent.
fn rebase_last_onto_root(repo: &mut jj_lib::repo::MutableRepo, [_, last]: &[String; 2]) {
    let location = jj_lib::rewrite::MoveCommitsLocation {
        new_parent_ids: vec![repo.store().root_commit_id().clone()],
        new_child_ids: vec![],
        target: jj_lib::rewrite::MoveCommitsTarget::Commits(vec![
            CommitId::try_from_hex(last).unwrap(),
        ]),
    };
    let options = jj_lib::rewrite::RebaseOptions::default();
    pollster::block_on(jj_lib::rewrite::move_commits(repo, &location, &options)).unwrap();
}

/// `commit`'s tree with `w/two.txt` restored from its parent's, as a
/// `jj restore` of the path or the first half of a `jj split` writes it.
fn tree_without_two(
    repo: &jj_lib::repo::MutableRepo,
    commit: &jj_lib::commit::Commit,
) -> jj_lib::merged_tree::MergedTree {
    let parent =
        pollster::block_on(repo.store().get_commit_async(&commit.parent_ids()[0])).unwrap();
    pollster::block_on(jj_lib::rewrite::restore_tree(
        &parent.tree(),
        &commit.tree(),
        "the parent".to_owned(),
        "the last snapshot".to_owned(),
        &jj_lib::matchers::FilesMatcher::new([
            RepoPathBuf::from_internal_string("w/two.txt").unwrap()
        ]),
    ))
    .unwrap()
}

/// `jj split -r <last> w/one.txt`, as jj 0.47.1 writes one: the first half
/// keeps `last`'s change id and parents, with `last`'s tree minus
/// `w/two.txt`; the second half is a new change on the first with `last`'s
/// tree, both are recorded as made from `last`, and `last`'s children are
/// rebased onto the second half. Returns the second half's commit.
fn split_last_halves(repo: &mut jj_lib::repo::MutableRepo, [_, last]: &[String; 2]) -> String {
    let last = commit_of(repo, last);
    let first_tree = tree_without_two(repo, &last);
    let first =
        pollster::block_on(repo.rewrite_commit(&last).set_tree(first_tree).write()).unwrap();
    let second = pollster::block_on(
        repo.rewrite_commit(&last)
            .set_parents(vec![first.id().clone()])
            .set_tree(last.tree())
            .generate_new_change_id()
            .write(),
    )
    .unwrap();
    repo.set_rewritten_commit(last.id().clone(), second.id().clone());
    second.id().hex()
}

/// Another client's `jj restore --from <last's parent> w/two.txt`:
/// `last` rewritten with the file restored from its parent's tree.
fn restore_last(repo: &mut jj_lib::repo::MutableRepo, [_, last]: &[String; 2]) {
    let last = commit_of(repo, last);
    let tree = tree_without_two(repo, &last);
    pollster::block_on(repo.rewrite_commit(&last).set_tree(tree).write()).unwrap();
}

/// [`stacked_beside_a_client`], and Reef's snapshots of both workspaces.
/// Asserts that both keep `w/one.txt` and `w/two.txt`, the upper also
/// `w/b.txt` and `w/c.txt`, and that both changes diverge.
async fn keeps_beside_a_client(
    move_branch: fn(&Path, &[String; 2]),
    description: &'static str,
    edit: impl FnOnce(&mut jj_lib::repo::MutableRepo, &[String; 2]) + Send + 'static,
) {
    let (daemon, repo) = colocated_fixture().await;
    let (stack, _) = stacked_beside_a_client(&daemon, &repo, move_branch, description, edit).await;

    stack.snapshot(&daemon, &repo).await;
    assert_keeps(&daemon, &repo, &stack.upper, &["w/b.txt", "w/c.txt"]).await;
    assert_keeps(&daemon, &repo, &stack.lower, &[]).await;
}

// #380 review, F1: a jj client loaded before the upper workspace's last
// snapshot abandons the lower change. The merge of the two heads rebases
// the upper snapshot off it, which is no decision about the snapshot.
#[tokio::test(flavor = "multi_thread")]
async fn a_stacked_workspace_keeps_the_change_below_over_an_abandon_beside_its_snapshot() {
    Box::pin(keeps_beside_a_client(
        keep_branch,
        "abandon commit",
        abandon_last,
    ))
    .await;
}

// #380 review, F1: the same with the jj CLI's import of a deleted branch
// (#381), loaded before the upper snapshot.
#[tokio::test(flavor = "multi_thread")]
async fn a_stacked_workspace_keeps_the_change_below_over_an_import_of_a_deleted_branch_beside_its_snapshot()
 {
    Box::pin(keeps_beside_a_client(
        delete_branch,
        "import git refs",
        import_refs,
    ))
    .await;
}

// #380 review, F1: the same with the jj CLI's import of a branch moved
// back (#380).
#[tokio::test(flavor = "multi_thread")]
async fn a_stacked_workspace_keeps_the_change_below_over_an_import_of_a_branch_moved_back_beside_its_snapshot()
 {
    Box::pin(keeps_beside_a_client(
        move_branch_back,
        "import git refs",
        import_refs,
    ))
    .await;
}

// #380 review round 4, F2: the same with another client's `jj op revert`
// of the lower workspace's last snapshot.
#[tokio::test(flavor = "multi_thread")]
async fn a_stacked_workspace_keeps_the_change_below_over_a_revert_beside_its_snapshot() {
    Box::pin(keeps_beside_a_client(
        keep_branch,
        "revert operation",
        revert_last,
    ))
    .await;
}

// #396: a jj client loaded before the upper snapshot splits the lower
// change, and the merge of the two heads rebases the upper snapshot onto
// the first half. The client put it on the second half, so no head agrees
// with the merge's rebase: the upper workspace keeps every file and
// diverges.
#[tokio::test(flavor = "multi_thread")]
async fn a_stacked_workspace_keeps_the_change_below_over_a_split_beside_its_snapshot() {
    let (daemon, repo) = colocated_fixture().await;
    let (stack, _) = stacked_beside_a_client(
        &daemon,
        &repo,
        keep_branch,
        "split commit",
        |repo, snapshots| {
            split_last_halves(repo, snapshots);
        },
    )
    .await;

    stack.snapshot(&daemon, &repo).await;
    assert_keeps(&daemon, &repo, &stack.upper, &["w/b.txt", "w/c.txt"]).await;
}

// #396: the same with the client's `jj rebase -r` of the lower change. It
// put the upper commit on the lower change's old parent; the merge put it
// on the moved change, whose tree has no `README`.
#[tokio::test(flavor = "multi_thread")]
async fn a_stacked_workspace_keeps_the_change_below_over_a_rebase_of_it_beside_its_snapshot() {
    let (daemon, repo) = colocated_fixture().await;
    let (stack, _) = stacked_beside_a_client(
        &daemon,
        &repo,
        keep_branch,
        "rebase commit",
        rebase_last_onto_root,
    )
    .await;

    stack.snapshot(&daemon, &repo).await;
    assert_keeps(
        &daemon,
        &repo,
        &stack.upper,
        &["w/b.txt", "w/c.txt", "README"],
    )
    .await;
}

// ADR 0092's single-operation path, which the rule must not disturb: one
// operation split the lower change and rebased the upper commit onto the
// second half, so no merge of operation heads is judged and the upper
// workspace follows it. Tests 1 and 2 are the ones that reach `merged`.
#[tokio::test(flavor = "multi_thread")]
async fn a_stacked_workspace_follows_a_split_of_the_change_below() {
    let (daemon, repo) = colocated_fixture().await;
    let stack = stacked(&daemon, &repo).await;
    let second = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let made = std::sync::Arc::clone(&second);
    let snapshots = stack.snapshots.clone();
    another_client(&repo, "split commit", move |repo| {
        *made.lock().unwrap() = split_last_halves(repo, &snapshots);
    })
    .await;
    let second = second.lock().unwrap().clone();

    stack.snapshot(&daemon, &repo).await;
    let row = inspect(&daemon, &repo, &stack.upper).await;
    assert!(!row.divergent, "the upper change follows the split");
    assert_eq!(
        parents_of(&repo.root, &row.commit_id).await,
        vec![second],
        "the upper commit is on the second half"
    );
    for path in ["w/one.txt", "w/two.txt", "w/b.txt"] {
        assert!(
            Path::new(&stack.upper.path).join(path).is_file(),
            "{path} on disk"
        );
        assert!(
            tree_has(&repo.root, &row.commit_id, path).await,
            "{path} is in the upper workspace's commit"
        );
    }
}

// #396: a client loaded before the upper snapshot restores `w/two.txt` out
// of the lower change. It moved the upper commit itself, onto the same
// change below, so the merge agrees and the upper workspace follows it.
#[tokio::test(flavor = "multi_thread")]
async fn a_stacked_workspace_follows_a_restore_below_beside_its_snapshot() {
    let (daemon, repo) = colocated_fixture().await;
    let (stack, _) = stacked_beside_a_client(
        &daemon,
        &repo,
        keep_branch,
        "restore w/two.txt",
        restore_last,
    )
    .await;

    stack.snapshot(&daemon, &repo).await;
    let row = inspect(&daemon, &repo, &stack.upper).await;
    assert!(!row.divergent, "the upper change follows the restore");
    for path in ["w/one.txt", "w/b.txt", "w/c.txt"] {
        assert!(
            Path::new(&stack.upper.path).join(path).is_file(),
            "{path} on disk"
        );
        assert!(
            tree_has(&repo.root, &row.commit_id, path).await,
            "{path} is in the upper workspace's commit"
        );
    }
    assert!(
        !Path::new(&stack.upper.path).join("w/two.txt").exists(),
        "w/two.txt left the disk"
    );
    assert!(
        !tree_has(&repo.root, &row.commit_id, "w/two.txt").await,
        "w/two.txt left the commit"
    );
}

// #396: the client loaded the head before the upper workspace existed, so
// no head had it to move. The merge rebased it onto the restored change
// below; no head agrees, and the workspace keeps the file and diverges.
#[tokio::test(flavor = "multi_thread")]
async fn a_workspace_created_beside_a_restore_below_keeps_its_files() {
    let (daemon, repo) = colocated_fixture().await;
    let (lower, _hold_lower, snapshots) = snapshotted_twice(&daemon, &repo).await;
    git(&repo.root, &[], &["branch", "review", &snapshots[1]]);
    jj_cli_import(&repo).await;
    let loaded = head_op(&repo).await;
    let upper = create(
        &daemon,
        &repo,
        Some(create_workspace_request::Start::NewOn(snapshots[1].clone())),
    )
    .await;
    let _hold_upper = daemon
        .handle
        .state()
        .manager
        .scheduler()
        .pause(id_of(&upper));
    write(&upper, "w/b.txt", "b\n");
    daemon
        .client
        .snapshot_workspace(&repo.id, &upper.id, "")
        .await
        .unwrap();
    let restore = snapshots.clone();
    another_client_at(&repo, Some(loaded), "restore w/two.txt", move |repo| {
        restore_last(repo, &restore);
    })
    .await
    .unwrap();

    for ws in [&upper, &lower] {
        daemon
            .client
            .snapshot_workspace(&repo.id, &ws.id, "")
            .await
            .unwrap();
    }
    assert_keeps(&daemon, &repo, &upper, &["w/b.txt"]).await;
}

/// [`stacked`] workspaces, another client's `edit` of the lower change in
/// one operation, and Reef's snapshots of both. Asserts that the upper
/// workspace keeps the lower change's files and its own, and diverges.
/// Returns the daemon, the repository and the stack.
async fn stacked_keeps_over_a_client(
    description: &'static str,
    edit: impl FnOnce(&mut jj_lib::repo::MutableRepo, &[String; 2]) + Send + 'static,
) -> (TestDaemon, SyntheticRepo, Stacked) {
    let (daemon, repo) = colocated_fixture().await;
    let stack = stacked(&daemon, &repo).await;
    let snapshots = stack.snapshots.clone();
    another_client(&repo, description, move |repo| edit(repo, &snapshots)).await;

    stack.snapshot(&daemon, &repo).await;
    assert_keeps(&daemon, &repo, &stack.upper, &["w/b.txt"]).await;
    (daemon, repo, stack)
}

// #380 review round 4, F2: another client's `jj op revert` of the lower
// workspace's last snapshot rebases the upper commit onto the snapshot
// before it, without the last one's file.
#[tokio::test(flavor = "multi_thread")]
async fn a_stacked_workspace_keeps_the_change_below_over_another_clients_revert_of_it() {
    let (daemon, repo, stack) =
        Box::pin(stacked_keeps_over_a_client("revert operation", revert_last)).await;
    assert_keeps(&daemon, &repo, &stack.lower, &[]).await;
}

// #380 review round 4, F3: another client's `jj rebase -r` of the lower
// change takes it out from under the upper workspace. That is a decision
// about the lower change, not the upper one.
#[tokio::test(flavor = "multi_thread")]
async fn a_stacked_workspace_keeps_the_change_below_over_another_clients_rebase_of_it() {
    let (daemon, repo, stack) = Box::pin(stacked_keeps_over_a_client(
        "rebase commit",
        rebase_last_onto_root,
    ))
    .await;
    let lower = inspect(&daemon, &repo, &stack.lower).await;
    assert_ne!(
        lower.commit_id, stack.snapshots[1],
        "the lower workspace followed its rebase"
    );
    assert!(!lower.divergent, "which was a decision about its commit");
}

// #380 review, F1: the counter-case. A git amend of the lower snapshot,
// imported by a jj client loaded before the upper snapshot, is followed,
// because the client's operation recorded the amend's predecessors.
#[tokio::test(flavor = "multi_thread")]
async fn a_stacked_workspace_follows_an_import_of_a_git_amend_below_beside_its_snapshot() {
    let (daemon, repo) = colocated_fixture().await;
    let (stack, _) =
        stacked_beside_a_client(&daemon, &repo, amend_branch, "import git refs", import_refs).await;

    stack.snapshot(&daemon, &repo).await;
    assert_follows_the_amend(&daemon, &repo, &stack).await;
}

// #380 review round 2, F2: the jj CLI commits its import and then the
// command's own operation, so the merge's parent is not the import. The
// amend recorded one operation down is still followed.
#[tokio::test(flavor = "multi_thread")]
async fn a_stacked_workspace_follows_an_import_of_a_git_amend_below_two_operations_beside_its_snapshot()
 {
    let (daemon, repo) = colocated_fixture().await;
    let (stack, client) =
        stacked_beside_a_client(&daemon, &repo, amend_branch, "import git refs", import_refs).await;
    let last = stack.snapshots[1].clone();
    another_client_at(&repo, Some(client), "create bookmark", move |repo| {
        let base = commit_of(repo, &last).parent_ids()[0].clone();
        let target = jj_lib::op_store::RefTarget::normal(base);
        repo.set_local_bookmark_target(jj_lib::ref_name::RefName::new("other"), target);
    })
    .await
    .unwrap();

    stack.snapshot(&daemon, &repo).await;
    assert_follows_the_amend(&daemon, &repo, &stack).await;
}

/// Asserts that the upper workspace of [`stacked_beside_a_client`] with
/// [`amend_branch`] is on the amend, with its own files, not divergent.
async fn assert_follows_the_amend(daemon: &TestDaemon, repo: &SyntheticRepo, stack: &Stacked) {
    let row = inspect(daemon, repo, &stack.upper).await;
    for (path, contents) in [
        ("w/two.txt", "amended\n"),
        ("w/b.txt", "b\n"),
        ("w/c.txt", "c\n"),
    ] {
        assert_eq!(
            std::fs::read_to_string(Path::new(&stack.upper.path).join(path)).unwrap(),
            contents,
            "{path} on disk"
        );
        assert!(
            tree_has(&repo.root, &row.commit_id, path).await,
            "{path} is in the upper workspace's commit"
        );
    }
    assert!(!row.divergent, "the upper change has not diverged");
}

/// A workspace on a new change on a merge commit of a workspace's last
/// snapshot (`w/one.txt`, `w/two.txt`) and another workspace's commit
/// (`w/zero.txt`), with `w/b.txt` snapshotted; then another client runs
/// `edit` with those two commits, and Reef snapshots the workspace.
/// Asserts that it keeps every file and diverges.
async fn on_a_merge_keeps_its_files(
    description: &'static str,
    edit: impl FnOnce(&mut jj_lib::repo::MutableRepo, [String; 2]) + Send + 'static,
) {
    let (daemon, repo) = colocated_fixture().await;
    let (_lower, _hold_lower, [_, last]) = snapshotted_twice(&daemon, &repo).await;
    let other = create(&daemon, &repo, None).await;
    let _hold_other = daemon
        .handle
        .state()
        .manager
        .scheduler()
        .pause(id_of(&other));
    write(&other, "w/zero.txt", "zero\n");
    daemon
        .client
        .snapshot_workspace(&repo.id, &other.id, "")
        .await
        .unwrap();
    let zero = inspect(&daemon, &repo, &other).await.commit_id;
    let made = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let (sides, merge) = ([last.clone(), zero.clone()], std::sync::Arc::clone(&made));
    another_client(&repo, "new merge commit", move |repo| {
        let parents: Vec<_> = sides.iter().map(|side| commit_of(repo, side)).collect();
        let tree = pollster::block_on(jj_lib::rewrite::merge_commit_trees(repo, &parents)).unwrap();
        let ids = parents.iter().map(|parent| parent.id().clone()).collect();
        let commit = pollster::block_on(repo.new_commit(ids, tree).write()).unwrap();
        *merge.lock().unwrap() = commit.id().hex();
    })
    .await;
    let merge = made.lock().unwrap().clone();
    let upper = create(
        &daemon,
        &repo,
        Some(create_workspace_request::Start::NewOn(merge)),
    )
    .await;
    let _hold_upper = daemon
        .handle
        .state()
        .manager
        .scheduler()
        .pause(id_of(&upper));
    write(&upper, "w/b.txt", "b\n");
    daemon
        .client
        .snapshot_workspace(&repo.id, &upper.id, "")
        .await
        .unwrap();
    another_client(&repo, description, move |repo| edit(repo, [last, zero])).await;

    daemon
        .client
        .snapshot_workspace(&repo.id, &upper.id, "")
        .await
        .unwrap();
    assert_keeps(&daemon, &repo, &upper, &["w/zero.txt", "w/b.txt"]).await;
}

// #380 review round 2, F3: another client abandons the merge's second
// parent. jj rebases the merge onto that commit's parent and the
// workspace's commit onto the rebased merge. That rebase is made from the
// merge, but it left a parent nobody rewrote.
#[tokio::test(flavor = "multi_thread")]
async fn a_workspace_on_a_merge_keeps_the_second_parents_files_over_another_clients_abandon_of_it()
{
    Box::pin(on_a_merge_keeps_its_files(
        "abandon commit",
        |repo, [_, zero]| {
            let commit = commit_of(repo, &zero);
            repo.record_abandoned_commit(&commit);
        },
    ))
    .await;
}

// #380 review round 3, F1: in one operation, another client describes the
// merge's first parent and abandons its second. The rebase left both: the
// first by a decision, the second by none, so it still does not count.
#[tokio::test(flavor = "multi_thread")]
async fn a_workspace_on_a_merge_keeps_the_second_parents_files_over_a_describe_of_the_first_and_an_abandon_of_the_second()
 {
    Box::pin(on_a_merge_keeps_its_files(
        "describe and abandon",
        |repo, [last, zero]| {
            let below = commit_of(repo, &last);
            let described = repo.rewrite_commit(&below).set_description("described");
            pollster::block_on(described.write()).unwrap();
            let commit = commit_of(repo, &zero);
            repo.record_abandoned_commit(&commit);
        },
    ))
    .await;
}

/// [`stacked`] workspaces and a third on a new change on the upper one's
/// commit, with `w/t.txt` snapshotted; `git branch review <last>` imported
/// by `importer`, the branch moved back to the lower workspace's first
/// snapshot and imported again, and Reef's snapshots of all three, the
/// top first. Asserts that the top and upper workspaces keep every file
/// below them and diverge.
async fn two_above_a_branch_moved_back(importer: Importer) {
    let (daemon, repo) = colocated_fixture().await;
    let stack = stacked(&daemon, &repo).await;
    let top = create(
        &daemon,
        &repo,
        Some(create_workspace_request::Start::NewOn(stack.above.clone())),
    )
    .await;
    let _hold = daemon.handle.state().manager.scheduler().pause(id_of(&top));
    write(&top, "w/t.txt", "t\n");
    daemon
        .client
        .snapshot_workspace(&repo.id, &top.id, "")
        .await
        .unwrap();
    git(&repo.root, &[], &["branch", "review", &stack.snapshots[1]]);
    importer.import(&daemon, &repo).await;
    move_branch_back(&repo.root, &stack.snapshots);
    importer.import(&daemon, &repo).await;

    daemon
        .client
        .snapshot_workspace(&repo.id, &top.id, "")
        .await
        .unwrap();
    stack.snapshot(&daemon, &repo).await;
    assert_keeps(&daemon, &repo, &top, &["w/b.txt", "w/t.txt"]).await;
    assert_keeps(&daemon, &repo, &stack.upper, &["w/b.txt"]).await;
}

// #380 review, F3: jj rebases the top workspace's commit onto the upper
// one's rebase, which is made from the upper commit. That rebase is no
// decision either, so the top keeps the files below it too.
#[tokio::test(flavor = "multi_thread")]
async fn a_workspace_two_above_keeps_the_changes_below_over_reefs_import_of_a_branch_moved_back() {
    Box::pin(two_above_a_branch_moved_back(Importer::Reef)).await;
}

// #380 review, F3: the same with the jj CLI's import.
#[tokio::test(flavor = "multi_thread")]
async fn a_workspace_two_above_keeps_the_changes_below_over_the_jj_clis_import_of_a_branch_moved_back()
 {
    Box::pin(two_above_a_branch_moved_back(Importer::JjCli)).await;
}

// 8. The daemon sees the outside operation when it refreshes its head
// before the scan, so the scan finds the working copy fresh; the
// `RepoBehind` answer itself (an outside write between refresh and scan)
// is reef-lib's `stale_working_copy_detected` and
// `sibling_operation_is_reported`.
#[tokio::test(flavor = "multi_thread")]
async fn repo_behind_is_retried() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let b = create(&daemon, &repo, None).await;
        let _hold = daemon.handle.state().manager.scheduler().pause(id_of(&b));
        // Snapshot b through a second jj handle, as the `jj` CLI would: its
        // working copy moves past the daemon's head.
        write(&b, "outside.txt", "written outside the daemon\n");
        let state_dir = daemon
            .state_dir()
            .join("repos")
            .join(&repo.id)
            .join("wc")
            .join(&b.id);
        let (root, ws_root) = (repo.root.clone(), PathBuf::from(&b.path));
        let outside = tokio::task::spawn_blocking(move || {
            let main = pollster::block_on(Repo::open(&root, &test_settings())).unwrap();
            let mut ws = main.open_workspace(&ws_root, &state_dir).unwrap();
            pollster::block_on(ws.snapshot("outside the daemon")).unwrap()
        })
        .await
        .unwrap();
        assert!(outside.changed);

        write(&b, "inside.txt", "written after\n");
        let snapshot = daemon
            .client
            .snapshot_workspace(&repo.id, &b.id, "")
            .await
            .unwrap();
        assert!(snapshot.changed);
        let log = op_log(&repo.root).await;
        let op = log
            .iter()
            .find(|op| op.id.as_str() == op_id(snapshot.operation.as_ref()))
            .unwrap();
        assert_eq!(
            op.parents,
            std::slice::from_ref(&outside.op_id),
            "built on the newer operation"
        );
        assert!(tree_has(&repo.root, &snapshot.commit_id, "outside.txt").await);
        assert!(tree_has(&repo.root, &snapshot.commit_id, "inside.txt").await);
        assert!(!inspect(&daemon, &repo, &b).await.divergent);
    }
}

// 9
#[tokio::test(flavor = "multi_thread")]
async fn forgotten_workspace_is_recovered() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let ws = create(&daemon, &repo, None).await;
        let _hold = daemon.handle.state().manager.scheduler().pause(id_of(&ws));
        let name = format!("reef-{}", ws.id);
        let root = repo.root.clone();
        tokio::task::spawn_blocking(move || {
            let mut main = pollster::block_on(Repo::open(&root, &test_settings())).unwrap();
            pollster::block_on(main.forget_workspace(
                &name,
                &reef_lib::jj::OpMeta::new(
                    reef_lib::jj::OpKind::External,
                    "forget it behind the daemon's back",
                ),
            ))
            .unwrap();
        })
        .await
        .unwrap();
        write(&ws, "after-forget.txt", "kept\n");

        let snapshot = daemon
            .client
            .snapshot_workspace(&repo.id, &ws.id, "")
            .await
            .unwrap();
        assert!(snapshot.changed);
        let row = inspect(&daemon, &repo, &ws).await;
        assert_eq!(row.attention(), Attention::StaleRecovered);
        assert_ne!(row.change_id, ws.change_id, "a new change");
        assert_eq!(row.commit_id, snapshot.commit_id);
        assert!(tree_has(&repo.root, &snapshot.commit_id, "after-forget.txt").await);
        let wc: Vec<String> = open(&repo.root)
            .await
            .workspaces_on_commit(&snapshot.commit_id.parse().unwrap());
        assert_eq!(wc, [format!("reef-{}", ws.id)]);
    }
}

// 10
#[tokio::test(flavor = "multi_thread")]
async fn concurrency_is_bounded() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_with_on(backend, |config| {
            config.file.watcher.max_concurrent_scans = Some(2);
            // On Linux a background attach leaves each workspace `behind`, so
            // its first scans are full, and full scans of notify workspaces
            // take turns (R1.32): attached inline, these scans are narrowed and
            // run in parallel up to the bound.
            config.file.watcher.notify_attach_background = false;
        })
        .await;
        let mut workspaces = Vec::new();
        for _ in 0..20 {
            workspaces.push(create(&daemon, &repo, None).await);
        }
        let begun = Instant::now();
        for ws in &workspaces {
            write(ws, "parallel.txt", &ws.id);
        }
        for ws in &workspaces {
            let left = Duration::from_secs(10).saturating_sub(begun.elapsed());
            wait_for(left, "every workspace snapshotted", || async {
                !inspect(&daemon, &repo, ws)
                    .await
                    .last_snapshot_operation_id
                    .is_empty()
            })
            .await;
        }
        eprintln!("20 workspaces snapshotted in {:.2?}", begun.elapsed());
        let scheduler = daemon.handle.state().manager.scheduler();
        assert!(
            (1..=2).contains(&scheduler.max_running()),
            "{} scans ran at once",
            scheduler.max_running()
        );
    }
}

// 11
#[cfg(target_os = "linux")]
#[test]
fn inotify_limits_logged() {
    GIT_ONLY.announce();
    let (output, _state) = common::run_binary(&[("REEF_LOG_FORMAT", "json")]);
    let stderr = String::from_utf8(output.stderr).unwrap();
    let limits = stderr
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .find(|event| event["message"] == "inotify limits")
        .unwrap_or_else(|| panic!("no inotify limits event in:\n{stderr}"));
    assert!(limits["watches_count"].as_u64().is_some(), "{limits}");
    assert!(limits["instances_count"].as_u64().is_some(), "{limits}");
}

// A workspace that cannot be watched (its watcher failed to start) is
// marked `watch-failed` and still snapshotted by the fallback timer.
#[tokio::test(flavor = "multi_thread")]
async fn no_watcher_falls_back_to_the_timer() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        daemon.handle.state().manager.scheduler().refuse_watches();
        let ws = create(&daemon, &repo, None).await;
        assert_eq!(
            inspect(&daemon, &repo, &ws).await.attention(),
            Attention::WatchFailed
        );
        write(&ws, "unwatched.txt", "x\n");
        wait_for(
            FALLBACK + Duration::from_secs(1),
            "a fallback snapshot",
            || async {
                !inspect(&daemon, &repo, &ws)
                    .await
                    .last_snapshot_operation_id
                    .is_empty()
            },
        )
        .await;
        let row = inspect(&daemon, &repo, &ws).await;
        assert!(tree_has(&repo.root, &row.commit_id, "unwatched.txt").await);
    }
}

// A failed notify watch is retried on the fallback timer with backoff; a
// successful retry clears the mark and its inbox item.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_watch_is_retried_and_clears() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let scheduler = daemon.handle.state().manager.scheduler();
        scheduler.refuse_watches();
        let ws = create(&daemon, &repo, None).await;
        assert_eq!(
            inspect(&daemon, &repo, &ws).await.attention(),
            Attention::WatchFailed
        );
        let id = id_of(&ws);
        let state = daemon.handle.state();
        let deadline = Instant::now() + Duration::from_secs(10);
        while state
            .presence
            .daemon_entry(DaemonKey::Attention(id))
            .is_none()
        {
            assert!(Instant::now() < deadline, "no ATTENTION entry");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        scheduler.allow_watches();
        // Two failed macOS first-cookie confirms (`CONFIRM_TIMEOUT`, 10 s each)
        // can come before a retry attaches.
        let bound = FALLBACK * 3 + 2 * Duration::from_secs(10) + Duration::from_secs(10);
        wait_for(bound, "the retried watch to attach", || async {
            inspect(&daemon, &repo, &ws).await.attention() == Attention::Unspecified
        })
        .await;
        let deadline = Instant::now() + Duration::from_secs(10);
        while state
            .presence
            .daemon_entry(DaemonKey::Attention(id))
            .is_some()
        {
            assert!(Instant::now() < deadline, "the ATTENTION entry never ended");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Wait for the first full scan after the retry to finish taking the
        // journal, so a snapshot already in flight cannot take the write below.
        let journals = scheduler.journals();
        wait_for(bound, "the first full scan after the retry", || async {
            journals
                .journal_of(id)
                .is_some_and(|(_, stale)| stale.is_none())
        })
        .await;
        // Automatic snapshots paused: only the re-attached watch can mark the
        // workspace dirty, so the fallback timer cannot stand in for it. FSEvents
        // may not report a write made the instant a stream starts, so write
        // again until the watch reports one.
        let hold = scheduler.pause(id);
        let begun = Instant::now();
        while !scheduler.dirty().contains(&id) {
            write(&ws, "reattached.txt", "x\n");
            assert!(
                begun.elapsed() < bound,
                "the re-attached watch to report a write"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        drop(hold);
        wait_for(
            bound,
            "a snapshot after the retried watch attached",
            || async {
                let row = inspect(&daemon, &repo, &ws).await;
                !row.last_snapshot_operation_id.is_empty()
                    && tree_has(&repo.root, &row.commit_id, "reattached.txt").await
            },
        )
        .await;
    }
}

// A workspace whose watch works waits `watched_fallback_interval` for a
// fallback snapshot, so idle watched workspaces are not all rescanned every
// `fallback_interval` (R1.23); one whose watch failed waits only
// `fallback_interval`.
#[tokio::test(flavor = "multi_thread")]
async fn only_unwatched_workspaces_get_the_short_fallback() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_with_on(backend, |config| {
            config.file.watcher.watched_fallback_interval = Duration::from_hours(1);
            // A background attach (Linux, R1.32) leaves the workspace `behind`
            // until its first full scan, which the dropped events never start.
            config.file.watcher.notify_attach_background = false;
        })
        .await;
        let scheduler = daemon.handle.state().manager.scheduler();
        // Events are lost, so only a fallback snapshot can take the writes.
        scheduler.pause_watcher();
        let watched = create(&daemon, &repo, None).await;
        scheduler.refuse_watches();
        let unwatched = create(&daemon, &repo, None).await;
        assert_eq!(
            inspect(&daemon, &repo, &watched).await.attention(),
            Attention::Unspecified
        );
        assert_eq!(
            inspect(&daemon, &repo, &unwatched).await.attention(),
            Attention::WatchFailed
        );
        write(&watched, "watched.txt", "x\n");
        write(&unwatched, "unwatched.txt", "x\n");
        wait_for(
            FALLBACK + Duration::from_secs(1),
            "a fallback snapshot of the unwatched workspace",
            || async {
                !inspect(&daemon, &repo, &unwatched)
                    .await
                    .last_snapshot_operation_id
                    .is_empty()
            },
        )
        .await;
        tokio::time::sleep(FALLBACK).await;
        assert_eq!(
            inspect(&daemon, &repo, &watched)
                .await
                .last_snapshot_operation_id,
            "",
            "the watched workspace was not rescanned after {FALLBACK:?} twice over"
        );
    }
}

// Post-snapshot hooks see every snapshot that ends well, after the row.
#[tokio::test(flavor = "multi_thread")]
async fn hooks_run_after_snapshots() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let state = daemon.handle.state();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (db, sink) = (
            std::sync::Arc::clone(&state.db),
            std::sync::Arc::clone(&seen),
        );
        state
            .manager
            .scheduler()
            .on_snapshot(Box::new(move |outcome| {
                let row = db.workspace(outcome.workspace).unwrap();
                sink.lock()
                    .unwrap()
                    .push((outcome.clone(), row.last_snapshot_op));
            }));
        let ws = create(&daemon, &repo, None).await;
        let _hold = state.manager.scheduler().pause(id_of(&ws));
        write(&ws, "hooked.txt", "x\n");
        let snapshot = daemon
            .client
            .snapshot_workspace(&repo.id, &ws.id, "")
            .await
            .unwrap();
        let seen = seen.lock().unwrap();
        let (outcome, row_op) = seen.last().expect("the hook ran");
        assert!(outcome.changed);
        assert_eq!(outcome.kind, reef_daemon::snapshot::SnapshotKind::Explicit);
        assert_eq!(
            outcome.op_id.to_string(),
            op_id(snapshot.operation.as_ref())
        );
        assert_eq!(
            row_op.as_deref(),
            Some(op_id(snapshot.operation.as_ref())),
            "the row came first"
        );
    }
}

// A released workspace is no longer tracked, so no watcher snapshot races
// its tear-down.
#[tokio::test(flavor = "multi_thread")]
async fn release_untracks() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let ws = create(&daemon, &repo, None).await;
        let scheduler = daemon.handle.state().manager.scheduler();
        assert!(scheduler.is_tracked(id_of(&ws)));
        daemon
            .client
            .release_workspace(&repo.id, &ws.id, true, false)
            .await
            .unwrap();
        assert!(!scheduler.is_tracked(id_of(&ws)));
    }
}

// Acceptance criterion (manual, numbers in the PR): with 20 active
// workspaces on the medium preset and the default watcher configuration, a
// write reaches the operation log within 2 s. Run with
// `cargo test --release -p reef-daemon --test snapshots -- --ignored --nocapture`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "manual measurement on the medium preset; prints its numbers"]
async fn medium_write_latency_with_twenty_workspaces() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = TestDaemon::with_synthetic_repo_on(backend, Preset::Medium).await;
        let mut workspaces = Vec::new();
        for _ in 0..20 {
            workspaces.push(create(&daemon, &repo, None).await);
        }
        // Let creation settle: no snapshot is pending anywhere.
        tokio::time::sleep(Duration::from_secs(2)).await;

        let mut one_at_a_time = Vec::new();
        for ws in workspaces.iter().take(5) {
            write(ws, "latency.txt", "one\n");
            let waited = wait_for(Duration::from_secs(10), "a watcher snapshot", || async {
                !inspect(&daemon, &repo, ws)
                    .await
                    .last_snapshot_operation_id
                    .is_empty()
            })
            .await;
            one_at_a_time.push(waited);
        }

        let mut before = Vec::new();
        for ws in &workspaces {
            before.push(inspect(&daemon, &repo, ws).await.last_snapshot_operation_id);
        }
        let begun = Instant::now();
        for ws in &workspaces {
            write(ws, "together.txt", "all\n");
        }
        let mut all_at_once = Vec::new();
        for (ws, before) in workspaces.iter().zip(&before) {
            let left = Duration::from_secs(20).saturating_sub(begun.elapsed());
            wait_for(left, "every workspace snapshotted", || async {
                let row = inspect(&daemon, &repo, ws).await;
                row.last_snapshot_operation_id != *before
                    && tree_has(&repo.root, &row.commit_id, "together.txt").await
            })
            .await;
            all_at_once.push(begun.elapsed());
        }
        eprintln!("medium preset, 20 active workspaces, default watcher configuration");
        eprintln!("one write at a time, write to operation log: {one_at_a_time:.2?}");
        eprintln!(
            "a write in all 20 at once, last one in the operation log after {:.2?}",
            all_at_once.iter().max().unwrap()
        );
        assert!(
            one_at_a_time
                .iter()
                .all(|waited| *waited < Duration::from_secs(2))
        );
    }
}

/// R1.06: a moved workspace is still watched (an overlay's is a new mount),
/// and the files the move itself wrote do not land in the new change.
#[tokio::test(flavor = "multi_thread")]
async fn moved_workspace_is_still_watched() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let other = create(&daemon, &repo, None).await;
        write(&other, "theirs.txt", "a second tree\n");
        let target = daemon
            .client
            .snapshot_workspace(&repo.id, &other.id, "")
            .await
            .unwrap()
            .commit_id;
        let ws = create(&daemon, &repo, None).await;
        let moved = daemon
            .client
            .move_workspace(reef_api::v1::MoveWorkspaceRequest {
                repo: repo.id.clone(),
                workspace: ws.id.clone(),
                target: Some(reef_api::v1::move_workspace_request::Target::NewOn(target)),
                ..Default::default()
            })
            .await
            .unwrap()
            .workspace
            .unwrap();

        write(&ws, "after-move.txt", "seen by the watcher\n");
        wait_for(Duration::from_secs(5), "a watcher snapshot", || async {
            let row = inspect(&daemon, &repo, &ws).await;
            row.commit_id != moved.commit_id
                && tree_has(&repo.root, &row.commit_id, "after-move.txt").await
        })
        .await;
        let row = inspect(&daemon, &repo, &ws).await;
        assert_eq!(row.change_id, moved.change_id, "the change moved to");
        assert!(tree_has(&repo.root, &row.commit_id, "theirs.txt").await);
    }
}

/// R1.29: a write made the moment `Create` returns is snapshotted by the
/// watcher, not by the fallback timer. On Linux the watch may still be
/// attaching (R1.32); the attach's full scan then catches the write within
/// the same bound on `small`. Tracking starts the `min_interval` clock, so
/// the first snapshot can start that long after the create; the Watchman
/// variant is in `tests/watchman.rs`.
#[tokio::test(flavor = "multi_thread")]
async fn write_right_after_create_is_snapshotted() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_with_on(backend, |config| {
            let watcher = &mut config.file.watcher;
            watcher.backend = reef_daemon::config::WatcherBackend::Notify;
            watcher.fallback_interval = Duration::from_mins(10);
        })
        .await;
        let watcher = &daemon.config.file.watcher;
        let bound = watcher.min_interval + watcher.debounce + Duration::from_secs(2);
        let ws = create(&daemon, &repo, None).await;
        write(&ws, "right-after-create.txt", "hello\n");
        assert_eq!(ws.watcher(), WatcherKind::Notify);
        let waited = wait_for(bound, "a watcher snapshot", || async {
            let row = inspect(&daemon, &repo, &ws).await;
            !row.last_snapshot_operation_id.is_empty()
                && tree_has(&repo.root, &row.commit_id, "right-after-create.txt").await
        })
        .await;
        eprintln!("a write right after create reached the operation log in {waited:.2?}");
    }
}

/// R1.32: a daemon whose notify watches attach in the background (Linux),
/// with no fallback timer that could stand in for the attach's full scan.
#[cfg(target_os = "linux")]
async fn attach_fixture_on(backend: TestBackend) -> (TestDaemon, SyntheticRepo) {
    fixture_with_on(backend, |config| {
        let watcher = &mut config.file.watcher;
        watcher.backend = reef_daemon::config::WatcherBackend::Notify;
        watcher.fallback_interval = Duration::from_mins(10);
        watcher.watched_fallback_interval = Duration::from_mins(10);
    })
    .await
}

/// The scheduler's snapshot outcomes from now on, as a hook collects them.
fn outcomes(
    daemon: &TestDaemon,
) -> std::sync::Arc<std::sync::Mutex<Vec<reef_daemon::snapshot::SnapshotOutcome>>> {
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = std::sync::Arc::clone(&seen);
    daemon
        .handle
        .state()
        .manager
        .scheduler()
        .on_snapshot(Box::new(move |outcome| {
            sink.lock().unwrap().push(outcome.clone());
        }));
    seen
}

/// The first outcome in `seen` for `ws` that `wanted` accepts, once there
/// is one, failing after `bound`. The hooks run after the row is written,
/// so a test that saw the row waits here too.
#[cfg(target_os = "linux")]
async fn outcome_where(
    seen: &std::sync::Mutex<Vec<reef_daemon::snapshot::SnapshotOutcome>>,
    ws: &Workspace,
    bound: Duration,
    what: &str,
    wanted: impl Fn(&reef_daemon::snapshot::SnapshotOutcome) -> bool,
) -> reef_daemon::snapshot::SnapshotOutcome {
    let id = id_of(ws);
    let find = || {
        seen.lock()
            .unwrap()
            .iter()
            .find(|outcome| outcome.workspace == id && wanted(outcome))
            .cloned()
    };
    wait_for(bound, what, || async { find().is_some() }).await;
    find().unwrap()
}

/// Background attaches the daemon logged for `ws`.
#[cfg(target_os = "linux")]
fn attached_lines(ws: &Workspace) -> usize {
    common::logs().count(&["workspace watch attached", &ws.id])
}

/// R1.32, 3: a write made while the created workspace's watch is still
/// queued is in its first watcher snapshot, a full scan taken once the
/// watch is up.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn write_before_the_watch_attaches_is_snapshotted() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = attach_fixture_on(backend).await;
        let seen = outcomes(&daemon);
        let scheduler = daemon.handle.state().manager.scheduler();
        let hold = scheduler.hold_attaches();
        let ws = create(&daemon, &repo, None).await;
        assert_eq!(ws.watcher(), WatcherKind::Notify);
        assert_eq!(ws.watch_state(), WatchState::Attaching);
        assert_eq!(
            ws.attention(),
            Attention::Unspecified,
            "attaching is not watch-failed"
        );
        write(&ws, "before-the-watch.txt", "early\n");
        tokio::time::sleep(Duration::from_millis(500)).await;
        let row = inspect(&daemon, &repo, &ws).await;
        assert_eq!(row.watch_state(), WatchState::Attaching);
        assert_eq!(row.attention(), Attention::Unspecified);
        assert_eq!(
            row.last_snapshot_operation_id, "",
            "nothing snapshots while held"
        );
        assert_eq!(scheduler.queued_attaches(), 1);

        let watcher = &daemon.config.file.watcher;
        let bound = watcher.min_interval + watcher.debounce + Duration::from_secs(2);
        let released = Instant::now();
        drop(hold);
        wait_for(bound, "the attach's snapshot", || async {
            let row = inspect(&daemon, &repo, &ws).await;
            !row.last_snapshot_operation_id.is_empty()
                && tree_has(&repo.root, &row.commit_id, "before-the-watch.txt").await
        })
        .await;
        eprintln!(
            "a write before the watch attached reached the operation log {:.2?} after the release",
            released.elapsed()
        );
        let first = outcome_where(&seen, &ws, bound, "the first snapshot's hook", |_| true).await;
        assert_eq!(first.kind, reef_daemon::snapshot::SnapshotKind::Watcher);
        assert!(first.changed);
        assert!(!first.narrowed, "the attach's snapshot is a full scan");
        let row = inspect(&daemon, &repo, &ws).await;
        assert!(common::is_watched(&row), "{:?}", row.watch_state());
        assert_eq!(row.attention(), Attention::Unspecified);
        assert_eq!(attached_lines(&ws), 1);

        // The watch is up and reported: the next write's scan is narrowed.
        write(&ws, "after-the-watch.txt", "later\n");
        outcome_where(&seen, &ws, bound, "a narrowed snapshot", |outcome| {
            outcome.kind == reef_daemon::snapshot::SnapshotKind::Watcher && outcome.narrowed
        })
        .await;
    }
}

/// R1.32, 6: a release cancels a queued attach without waiting for it, and
/// a move during one leaves the workspace watched: an overlay's move
/// rewatches inline, taking the attach off the queue; otherwise the queued
/// attach runs once the hold ends. A full scan follows either way (the
/// rewatch's at the next event, the attach's at once).
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn release_and_move_during_a_pending_attach() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = attach_fixture_on(backend).await;
        let other = create(&daemon, &repo, None).await;
        write(&other, "theirs.txt", "a second tree\n");
        let target = daemon
            .client
            .snapshot_workspace(&repo.id, &other.id, "")
            .await
            .unwrap()
            .commit_id;
        let seen = outcomes(&daemon);
        let scheduler = daemon.handle.state().manager.scheduler();
        let hold = scheduler.hold_attaches();
        let a = create(&daemon, &repo, None).await;
        let b = create(&daemon, &repo, None).await;
        assert_eq!(
            (a.watch_state(), b.watch_state()),
            (WatchState::Attaching, WatchState::Attaching)
        );

        let begun = Instant::now();
        daemon
            .client
            .release_workspace(&repo.id, &b.id, false, false)
            .await
            .unwrap();
        eprintln!("released B in {:.2?}", begun.elapsed());
        assert!(!Path::new(&b.path).exists());
        assert_eq!(scheduler.queued_attaches(), 1);

        let moved = daemon
            .client
            .move_workspace(reef_api::v1::MoveWorkspaceRequest {
                repo: repo.id.clone(),
                workspace: a.id.clone(),
                target: Some(reef_api::v1::move_workspace_request::Target::NewOn(target)),
                ..Default::default()
            })
            .await
            .unwrap()
            .workspace
            .unwrap();
        let rewatched = matches!(a.backend(), Backend::Overlayfs | Backend::FuseOverlayfs);
        assert!(
            if rewatched {
                common::is_watched(&moved)
            } else {
                moved.watch_state() == WatchState::Attaching
            },
            "backend {:?}: {:?}",
            a.backend(),
            moved.watch_state()
        );
        let moved_at = Instant::now();
        drop(hold);
        wait_for(Duration::from_secs(10), "A's watch", || async {
            common::is_watched(&inspect(&daemon, &repo, &a).await)
        })
        .await;
        eprintln!("A watched {:.2?} after the move", moved_at.elapsed());
        write(&a, "after-move.txt", "seen by the watcher\n");
        wait_for(Duration::from_secs(5), "a watcher snapshot", || async {
            let row = inspect(&daemon, &repo, &a).await;
            tree_has(&repo.root, &row.commit_id, "after-move.txt").await
        })
        .await;
        // The rewatch marked A for a full scan, which its next event starts;
        // the queued attach's own event starts one.
        outcome_where(
            &seen,
            &a,
            Duration::from_secs(5),
            "a full watcher scan of A after the move",
            |outcome| {
                outcome.kind == reef_daemon::snapshot::SnapshotKind::Watcher && !outcome.narrowed
            },
        )
        .await;
        assert_eq!(attached_lines(&a), usize::from(!rewatched));
        assert_eq!(attached_lines(&b), 0);
        assert_eq!(scheduler.queued_attaches(), 0);
        assert!(!common::logs().has_line(&["cannot stop watching"]));
        assert_eq!(
            inspect(&daemon, &repo, &a).await.attention(),
            Attention::Unspecified
        );
    }
}

/// R1.32: `watcher.notify_attach_background = false` attaches inside the
/// create again: never `attaching`, even with the attach thread held, no
/// background attach logged, and a write right after is still snapshotted.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn background_attach_off_attaches_in_the_create() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_with_on(backend, |config| {
            let watcher = &mut config.file.watcher;
            watcher.backend = reef_daemon::config::WatcherBackend::Notify;
            watcher.fallback_interval = Duration::from_mins(10);
            watcher.watched_fallback_interval = Duration::from_mins(10);
            watcher.notify_attach_background = false;
        })
        .await;
        let scheduler = daemon.handle.state().manager.scheduler();
        let _hold = scheduler.hold_attaches();
        let ws = create(&daemon, &repo, None).await;
        assert!(common::is_watched(&ws), "{:?}", ws.watch_state());
        assert_eq!(scheduler.queued_attaches(), 0);
        write(&ws, "inline.txt", "x\n");
        let watcher = &daemon.config.file.watcher;
        let bound = watcher.min_interval + watcher.debounce + Duration::from_secs(2);
        wait_for(bound, "a watcher snapshot", || async {
            let row = inspect(&daemon, &repo, &ws).await;
            tree_has(&repo.root, &row.commit_id, "inline.txt").await
        })
        .await;
        assert_eq!(attached_lines(&ws), 0);
    }
}

/// #206 test 1: the full scan after a background attach does not wait for
/// `watcher.debounce`. It runs `min_interval` after the workspace's last
/// snapshot, and takes a write the explicit snapshot before it missed.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn the_attach_scan_does_not_wait_for_the_debounce() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_with_on(backend, |config| {
            let watcher = &mut config.file.watcher;
            watcher.backend = reef_daemon::config::WatcherBackend::Notify;
            watcher.debounce = Duration::from_hours(1);
            watcher.fallback_interval = Duration::from_hours(2);
            watcher.watched_fallback_interval = Duration::from_hours(2);
        })
        .await;
        let seen = outcomes(&daemon);
        let scheduler = daemon.handle.state().manager.scheduler();
        let hold = scheduler.hold_attaches();
        let ws = create(&daemon, &repo, None).await;
        assert_eq!(ws.watch_state(), WatchState::Attaching);
        write(&ws, "a.txt", "a\n");
        let explicit = daemon
            .client
            .snapshot_workspace(&repo.id, &ws.id, "")
            .await
            .unwrap();
        assert!(tree_has(&repo.root, &explicit.commit_id, "a.txt").await);
        write(&ws, "late.txt", "late\n");
        drop(hold);
        let bound = daemon.config.file.watcher.min_interval + Duration::from_secs(3);
        let scan = outcome_where(&seen, &ws, bound, "the attach's full scan", |outcome| {
            outcome.kind == reef_daemon::snapshot::SnapshotKind::Watcher && outcome.changed
        })
        .await;
        assert!(!scan.narrowed, "the attach's snapshot is a full scan");
        assert!(tree_has(&repo.root, scan.commit_id.as_str(), "late.txt").await);
    }
}

/// #206 test 2: under `no_automatic_snapshots` nothing snapshots a
/// workspace but the test, though its watch is up and sees the writes.
#[tokio::test(flavor = "multi_thread")]
async fn no_automatic_snapshots_takes_none() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = TestDaemon::with_synthetic_repo_and_on(
            backend,
            Preset::Small,
            reef_daemon::testing::no_automatic_snapshots,
        )
        .await;
        let seen = outcomes(&daemon);
        let scheduler = daemon.handle.state().manager.scheduler();
        // A no-op once attaches are inline: what the helper is for.
        let hold = scheduler.hold_attaches();
        let ws = create(&daemon, &repo, None).await;
        // On Linux this is the guard: a background attach would still be
        // `attaching` here, held, and its full scan would follow the release.
        assert!(common::is_watched(&ws), "{:?}", ws.watch_state());
        write(&ws, "a.txt", "a\n");
        daemon
            .client
            .snapshot_workspace(&repo.id, &ws.id, "")
            .await
            .unwrap();
        write(&ws, "late.txt", "late\n");
        drop(hold);
        tokio::time::sleep(Duration::from_secs(1)).await;
        write(&ws, "later.txt", "later\n");
        // Past `min_interval` and the scheduler's tick.
        tokio::time::sleep(Duration::from_secs(4)).await;
        let id = id_of(&ws);
        let watcher_snapshots: Vec<_> = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|outcome| {
                outcome.workspace == id
                    && outcome.kind == reef_daemon::snapshot::SnapshotKind::Watcher
            })
            .cloned()
            .collect();
        assert!(watcher_snapshots.is_empty(), "{watcher_snapshots:?}");
        let (paths, _) = scheduler.journals().journal_of(id).unwrap();
        for file in ["late.txt", "later.txt"] {
            assert!(
                paths.iter().any(|path| path.ends_with(file)),
                "{file}: {paths:?}"
            );
        }
    }
}

/// R1.32, 7: workspaces loaded at daemon start attach inline: right after
/// the restart none is attaching, and no background attach was logged.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn loaded_workspaces_attach_inline() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = attach_fixture_on(backend).await;
        let ws = create(&daemon, &repo, None).await;
        wait_for(Duration::from_secs(10), "the create's attach", || async {
            attached_lines(&ws) == 1
        })
        .await;
        let daemon = daemon.restart().await;
        let row = inspect(&daemon, &repo, &ws).await;
        assert!(common::is_watched(&row), "{:?}", row.watch_state());
        assert_eq!(
            daemon.handle.state().manager.scheduler().queued_attaches(),
            0
        );
        assert_eq!(attached_lines(&ws), 1, "the restart attached inline");
    }
}

// R1.30, 1: a watcher snapshot reports how its scan split between jj's
// working-copy load and the walk, both inside `scan_ms`.
#[tokio::test(flavor = "multi_thread")]
async fn scan_split_is_reported() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&seen);
        daemon
            .handle
            .state()
            .manager
            .scheduler()
            .on_snapshot(Box::new(move |outcome| {
                sink.lock().unwrap().push(outcome.clone());
            }));
        let ws = create(&daemon, &repo, None).await;
        write(&ws, "split.txt", "x\n");
        let id = id_of(&ws);
        let watcher = || {
            seen.lock()
                .unwrap()
                .iter()
                .rev()
                .find(|outcome| {
                    outcome.workspace == id
                        && outcome.kind == reef_daemon::snapshot::SnapshotKind::Watcher
                        && outcome.changed
                })
                .cloned()
        };
        wait_for(Duration::from_secs(10), "a watcher snapshot", || async {
            watcher().is_some()
        })
        .await;
        let outcome = watcher().unwrap();
        assert!(
            outcome.load_ms + outcome.walk_ms <= outcome.scan_ms,
            "load {} + walk {} > scan {}",
            outcome.load_ms,
            outcome.walk_ms,
            outcome.scan_ms
        );
    }
}
