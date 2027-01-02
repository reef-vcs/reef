//! A daemon in a temporary directory for integration tests, here and in
//! `reef-vcs` (enabled by the `testing` feature).

#![allow(
    clippy::expect_used,
    reason = "test fixtures; a panic is the failure report"
)]

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::connect::dns::Name;
use reef_api::v1::IfNotJj;
use reef_lib::jj::Repo;
use reef_lib::jj::git_export::{ExportProgress, ExportStep};
use reef_lib::jj::settings::{Identity, user_settings_with_max_new_file_size};
use reef_testing::synth::{self, Preset, Spec};
use tempfile::TempDir;

use crate::client::Client;
use crate::config::{Config, Paths};
use crate::daemon::{Daemon, DaemonHandle};

/// Above the generator's largest files, so a synthetic tree is tracked in
/// full.
const MAX_NEW_FILE_SIZE: u64 = 16 << 20;

/// Resolves every name to loopback, as a browser does a name under
/// `localhost`, such as the web UI's (#346): the system's resolver may not.
#[derive(Clone, Copy, Debug)]
pub struct Loopback;

impl tower::Service<Name> for Loopback {
    type Response = std::array::IntoIter<SocketAddr, 2>;
    type Error = std::io::Error;
    type Future = std::future::Ready<Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _name: Name) -> Self::Future {
        let addrs: [SocketAddr; 2] = [
            (Ipv4Addr::LOCALHOST, 0).into(),
            (Ipv6Addr::LOCALHOST, 0).into(),
        ];
        std::future::ready(Ok(addrs.into_iter()))
    }
}

/// How a test's HTTP client reaches the web UI by its name.
pub type WebConnector = HttpConnector<Loopback>;

/// A [`WebConnector`].
pub fn web_connector() -> WebConnector {
    HttpConnector::new_with_resolver(Loopback)
}

/// Turns off every automatic snapshot, so a test's snapshots are its own:
/// no debounced watcher snapshot, no fallback or full-scan timer, and no
/// full scan after a Linux background attach (R1.32, ADR 0028), which is
/// not debounced. Watches attach inside `Create`, as on macOS (#206).
pub fn no_automatic_snapshots(config: &mut Config) {
    let watcher = &mut config.file.watcher;
    watcher.debounce = Duration::from_hours(1);
    // Above the debounce, as `validate` requires.
    watcher.fallback_interval = Duration::from_hours(2);
    watcher.watched_fallback_interval = Duration::from_hours(2);
    watcher.notify_attach_background = false;
}

/// What [`on_backup_copy`] runs.
type CopyHook = Box<dyn FnMut(&Path) + Send>;

static BACKUP_COPY_HOOK: Mutex<Option<CopyHook>> = Mutex::new(None);

/// Runs `hook` with each file a backup or a restore is about to copy, and with a backup's
/// `git/` before a restore looks for it, on the thread that
/// copies it, which waits: a test changes a repository at a known point of its copy.
/// Nextest runs each test in its own process.
pub fn on_backup_copy(hook: impl FnMut(&Path) + Send + 'static) {
    *BACKUP_COPY_HOOK
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(Box::new(hook));
}

/// Runs the [`on_backup_copy`] hook on `path`.
pub(crate) fn before_copy(path: &Path) {
    if let Some(hook) = BACKUP_COPY_HOOK
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_mut()
    {
        hook(path);
    }
}

/// Where [`hold_registrations`] holds a registration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegisterHold {
    /// Before it takes its turn.
    Arriving,
    /// Between opening the repository and writing its row (#812).
    BeforeRow,
}

/// What [`hold_registrations`] holds, by [`RegisterHold`].
static REGISTER_HOLDS: [tokio::sync::RwLock<()>; 2] = [
    tokio::sync::RwLock::const_new(()),
    tokio::sync::RwLock::const_new(()),
];

/// Told each time a registration reaches a [`RegisterHold`].
static REGISTER_REACHED: [tokio::sync::Semaphore; 2] = [
    tokio::sync::Semaphore::const_new(0),
    tokio::sync::Semaphore::const_new(0),
];

/// Holds every registration at `at` while the guard lives. Nextest runs each
/// test in its own process.
pub async fn hold_registrations(at: RegisterHold) -> tokio::sync::RwLockWriteGuard<'static, ()> {
    REGISTER_HOLDS[at as usize].write().await
}

/// Waits until `count` more registrations have reached `at`.
pub async fn registrations_reached(at: RegisterHold, count: u32) {
    REGISTER_REACHED[at as usize]
        .acquire_many(count)
        .await
        .expect("the semaphore is never closed")
        .forget();
}

/// Called by a registration, on its blocking thread, at `at`.
pub(crate) fn registration_at(at: RegisterHold) {
    REGISTER_REACHED[at as usize].add_permits(1);
    let _held = REGISTER_HOLDS[at as usize].blocking_read();
}

/// Where [`hold_creates`] holds a create.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CreateHold {
    /// After its repository is resolved, before its base step starts.
    BeforeBase,
    /// After its row and lease are written.
    AfterRow,
    /// In its base step, held past a caller that gives up, as a base
    /// checkout already running goes on (#188, #592).
    InBase,
}

/// What [`hold_creates`] holds, by [`CreateHold`].
static HOLDS: [tokio::sync::RwLock<()>; 3] = [
    tokio::sync::RwLock::const_new(()),
    tokio::sync::RwLock::const_new(()),
    tokio::sync::RwLock::const_new(()),
];

/// Told when a create held in its base step has seen its caller give up.
static CALLER_GONE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(0);

/// Holds the upgrade witness backfill at its start while a test holds
/// [`hold_witness_backfill`]. Nextest runs each test in its own process.
static WITNESS_BACKFILL_HOLD: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());
/// Told each time a witness backfill reaches [`hold_witness_backfill`].
static WITNESS_BACKFILL_REACHED: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(0);
/// Told each time a witness backfill pass finishes, marker written or not.
static WITNESS_BACKFILL_DONE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(0);

/// Holds the upgrade witness backfill at its start while the guard lives, so
/// a test can check that daemon start does not wait for it.
pub async fn hold_witness_backfill() -> tokio::sync::RwLockWriteGuard<'static, ()> {
    WITNESS_BACKFILL_HOLD.write().await
}

/// Waits until a witness backfill reaches [`hold_witness_backfill`].
pub async fn witness_backfill_reached() {
    let _permit = WITNESS_BACKFILL_REACHED
        .acquire()
        .await
        .expect("the semaphore is never closed");
}

/// Waits until a witness backfill pass finishes.
pub async fn witness_backfill_done() {
    let _permit = WITNESS_BACKFILL_DONE
        .acquire()
        .await
        .expect("the semaphore is never closed");
}

/// Clears signals left by earlier passes in a test that starts daemons more
/// than once.
pub fn drain_witness_backfill_signals() {
    while let Ok(permit) = WITNESS_BACKFILL_REACHED.try_acquire() {
        std::mem::forget(permit);
    }
    while let Ok(permit) = WITNESS_BACKFILL_DONE.try_acquire() {
        std::mem::forget(permit);
    }
}

/// Called at the start of the witness backfill: signals that it reached the
/// hold and blocks there while a test holds [`hold_witness_backfill`].
pub(crate) fn witness_backfill_at() {
    WITNESS_BACKFILL_REACHED.add_permits(1);
    let _held = WITNESS_BACKFILL_HOLD.blocking_read();
}

/// Called when a witness backfill pass finishes.
pub(crate) fn witness_backfill_finished() {
    WITNESS_BACKFILL_DONE.add_permits(1);
}

/// Holds every create at `at` while the guard lives, or until its caller
/// stops waiting, so a test can drop the client there (#198). Nextest runs
/// each test in its own process.
pub async fn hold_creates(at: CreateHold) -> tokio::sync::RwLockWriteGuard<'static, ()> {
    HOLDS[at as usize].write().await
}

/// Where a create waits while a test holds [`hold_creates`] at `at`, or
/// until `abandoned`, its
/// [`CreateSpec::abandoned`](crate::workspace::CreateSpec::abandoned), is
/// cancelled.
pub(crate) async fn create_at(at: CreateHold, abandoned: &tokio_util::sync::CancellationToken) {
    tokio::select! {
        _held = HOLDS[at as usize].read() => {}
        () = abandoned.cancelled() => {}
    }
}

/// Waits until a create held in its base step ([`CreateHold::InBase`]) has
/// seen its caller give up.
pub async fn base_caller_gone() {
    let _permit = CALLER_GONE
        .acquire()
        .await
        .expect("the semaphore is never closed");
}

/// Holds a create in its base step while a test holds
/// [`CreateHold::InBase`]. Unlike [`create_at`], a caller that gives up
/// does not end the hold: a base checkout already running goes on (#188,
/// #592). Signals [`base_caller_gone`] when the caller gives up.
pub(crate) async fn base_step(abandoned: &tokio_util::sync::CancellationToken) {
    let hold = HOLDS[CreateHold::InBase as usize].read();
    tokio::pin!(hold);
    tokio::select! {
        _held = &mut hold => {}
        () = abandoned.cancelled() => {
            CALLER_GONE.add_permits(1);
            let _held = hold.await;
        }
    }
}

/// Holds every export at its first step of a kind while a test holds
/// [`hold_exports`].
static EXPORT_HOLD: std::sync::RwLock<Option<ExportStep>> = std::sync::RwLock::new(None);
static EXPORT_GATE: Mutex<()> = Mutex::new(());
static EXPORT_REACHED: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(0);
static EXPORT_CANCELLING: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(0);

/// Lets held exports go on when dropped.
#[must_use = "dropping the guard releases the export at once"]
#[derive(Debug)]
pub struct ExportHold(
    Option<std::sync::mpsc::Sender<()>>,
    Option<std::thread::JoinHandle<()>>,
);

impl Drop for ExportHold {
    fn drop(&mut self) {
        *EXPORT_HOLD.write().expect("the hold") = None;
        self.0.take();
        if let Some(holder) = self.1.take() {
            let _ = holder.join();
        }
    }
}

/// Holds every export at its first step of the kind `at`, until what is returned is
/// dropped. The export's walk is then part way, on its blocking thread.
pub fn hold_exports(at: ExportStep) -> ExportHold {
    let (release, released) = std::sync::mpsc::channel::<()>();
    let (held, holds) = std::sync::mpsc::channel();
    // A thread of its own holds the gate: its guard cannot cross a test's awaits.
    let holder = std::thread::spawn(move || {
        let _gate = EXPORT_GATE.lock().expect("the gate");
        held.send(()).expect("the test waits");
        let _ = released.recv();
    });
    holds.recv().expect("the gate is taken");
    *EXPORT_HOLD.write().expect("the hold") = Some(at);
    ExportHold(Some(release), Some(holder))
}

/// Waits until an export reaches [`hold_exports`]' hold.
pub async fn export_reached() {
    let permit = EXPORT_REACHED.acquire().await;
    permit.expect("the semaphore is never closed").forget();
}

/// Waits until the daemon has told a running export to stop.
pub async fn export_cancelled() {
    let permit = EXPORT_CANCELLING.acquire().await;
    permit.expect("the semaphore is never closed").forget();
}

/// An export took a step, on its blocking thread.
pub(crate) fn export_step(progress: ExportProgress) {
    if *EXPORT_HOLD.read().expect("the hold") == Some(progress.step) {
        EXPORT_REACHED.add_permits(1);
        drop(EXPORT_GATE.lock().expect("the gate"));
    }
}

/// The daemon told an export to stop.
pub(crate) fn export_cancelling() {
    EXPORT_CANCELLING.add_permits(1);
}

/// Holds every rewrite in its spawned task while a test holds
/// [`hold_rewrites`]. Nextest runs each test in its own process.
static REWRITE_HOLD: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

/// Taken when a rewrite reaches [`hold_rewrites`]' hold.
static REWRITE_REACHED: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(0);

/// Told when a rewrite held in its spawned task has seen its caller give up.
static REWRITE_CALLER_GONE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(0);

/// Holds every rewrite in its spawned task while the guard lives, so a test
/// can reset its request there (#614).
pub async fn hold_rewrites() -> tokio::sync::RwLockWriteGuard<'static, ()> {
    REWRITE_HOLD.write().await
}

/// Waits until a rewrite reaches [`hold_rewrites`]' hold.
pub async fn rewrite_reached() {
    let _permit = REWRITE_REACHED
        .acquire()
        .await
        .expect("the semaphore is never closed");
}

/// Waits until a rewrite held in its spawned task ([`hold_rewrites`]) has
/// seen its caller give up.
pub async fn rewrite_caller_gone() {
    let _permit = REWRITE_CALLER_GONE
        .acquire()
        .await
        .expect("the semaphore is never closed");
}

/// Holds a rewrite in its spawned task while a test holds
/// [`hold_rewrites`]. A caller that gives up does not end the hold: the
/// rewrite already spawned goes on, as a rewrite does after a reset
/// (#614). Signals [`rewrite_caller_gone`] when the caller gives up.
pub(crate) async fn rewrite_step(cancelled: &tokio_util::sync::CancellationToken) {
    // Only a held rewrite signals; an unheld one, as every other test's
    // rewrites are, goes straight through.
    if REWRITE_HOLD.try_read().is_ok() {
        return;
    }
    REWRITE_REACHED.add_permits(1);
    let hold = REWRITE_HOLD.read();
    tokio::pin!(hold);
    tokio::select! {
        _held = &mut hold => {}
        () = cancelled.cancelled() => {
            REWRITE_CALLER_GONE.add_permits(1);
            let _held = hold.await;
        }
    }
}

/// Told when a snapshot has seen its caller give up.
static SNAPSHOT_CALLER_GONE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(0);

/// Waits until a snapshot has seen its caller give up: a read's, an explicit
/// snapshot's, a move's (its `new_on` check's or its own) or a release's
/// final snapshot.
pub async fn snapshot_caller_gone() {
    let _permit = SNAPSHOT_CALLER_GONE
        .acquire()
        .await
        .expect("the semaphore is never closed");
}

/// Signals [`snapshot_caller_gone`] when dropped while a snapshot waits at a
/// held scan, in the future awaiting a snapshot: a caller that resets the
/// request drops it while the spawned snapshot goes on (#614, #619). A
/// normal return drops it too, so one with no snapshot at the hold leaves
/// the signal alone.
pub(crate) struct SnapshotCaller<'a>(&'a crate::snapshot::Scheduler);

impl Drop for SnapshotCaller<'_> {
    fn drop(&mut self) {
        if self.0.held_scans() > 0 {
            SNAPSHOT_CALLER_GONE.add_permits(1);
        }
    }
}

/// A [`SnapshotCaller`] guard for `scheduler`.
pub(crate) fn snapshot_caller(scheduler: &crate::snapshot::Scheduler) -> SnapshotCaller<'_> {
    SnapshotCaller(scheduler)
}

/// One daemon's hold on its comment writes. A process-wide one would let
/// tests that share a process under `cargo test` take each other's signals
/// (#734).
#[derive(Debug)]
pub struct CommentHold {
    writes: tokio::sync::RwLock<()>,
    reached: tokio::sync::Semaphore,
    caller_gone: tokio::sync::Semaphore,
}

impl Default for CommentHold {
    fn default() -> Self {
        CommentHold {
            writes: tokio::sync::RwLock::default(),
            reached: tokio::sync::Semaphore::new(0),
            caller_gone: tokio::sync::Semaphore::new(0),
        }
    }
}

impl CommentHold {
    /// Holds every comment write in its spawned task while the guard lives,
    /// so a test can reset its request there (#619).
    pub async fn hold(&self) -> tokio::sync::RwLockWriteGuard<'_, ()> {
        self.writes.write().await
    }

    /// Waits until a comment write reaches the hold.
    pub async fn reached(&self) {
        let _permit = self
            .reached
            .acquire()
            .await
            .expect("the semaphore is never closed");
    }

    /// Waits until a held comment write has seen its caller give up.
    pub async fn caller_gone(&self) {
        let _permit = self
            .caller_gone
            .acquire()
            .await
            .expect("the semaphore is never closed");
    }

    /// Holds a comment write in its spawned task while a test holds
    /// [`CommentHold::hold`]. A caller that gives up does not end the hold:
    /// the write already spawned goes on (#619).
    pub(crate) async fn step(&self) {
        if self.writes.try_read().is_ok() {
            return;
        }
        self.reached.add_permits(1);
        let _held = self.writes.read().await;
    }

    /// A [`CommentCaller`] guard.
    pub(crate) fn caller(&self) -> CommentCaller<'_> {
        CommentCaller(self)
    }
}

/// Signals [`CommentHold::caller_gone`] when dropped while a comment write is
/// held, in the handler future: a reset request drops it while the spawned
/// write goes on (#619).
pub(crate) struct CommentCaller<'a>(&'a CommentHold);

impl Drop for CommentCaller<'_> {
    fn drop(&mut self) {
        if self.0.writes.try_read().is_err() {
            self.0.caller_gone.add_permits(1);
        }
    }
}

/// Holds every lifecycle transition in its spawned task while a test holds
/// [`hold_transitions`]. Nextest runs each test in its own process.
static TRANSITION_HOLD: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

/// Taken when a transition reaches [`hold_transitions`]' hold.
static TRANSITION_REACHED: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(0);

/// Told when a transition held in its spawned task has seen its caller give
/// up.
static TRANSITION_CALLER_GONE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(0);

/// Holds every lifecycle transition in its spawned task while the guard
/// lives, so a test can reset its request there (#619).
pub async fn hold_transitions() -> tokio::sync::RwLockWriteGuard<'static, ()> {
    TRANSITION_HOLD.write().await
}

/// Waits until a transition reaches [`hold_transitions`]' hold.
pub async fn transition_reached() {
    let _permit = TRANSITION_REACHED
        .acquire()
        .await
        .expect("the semaphore is never closed");
}

/// Waits until a transition held in its spawned task ([`hold_transitions`])
/// has seen its caller give up.
pub async fn transition_caller_gone() {
    let _permit = TRANSITION_CALLER_GONE
        .acquire()
        .await
        .expect("the semaphore is never closed");
}

/// Holds a transition in its spawned task while a test holds
/// [`hold_transitions`]. A caller that gives up does not end the hold: the
/// transition already spawned goes on (#619). Signals [`transition_reached`]
/// when it reaches the hold.
pub(crate) async fn transition_step() {
    if TRANSITION_HOLD.try_read().is_ok() {
        return;
    }
    TRANSITION_REACHED.add_permits(1);
    let _held = TRANSITION_HOLD.read().await;
}

/// Signals [`transition_caller_gone`] when dropped while a transition is
/// held, in the future awaiting it: a reset request drops it while the
/// spawned transition goes on (#619).
pub(crate) struct TransitionCaller(());

impl Drop for TransitionCaller {
    fn drop(&mut self) {
        if TRANSITION_HOLD.try_read().is_err() {
            TRANSITION_CALLER_GONE.add_permits(1);
        }
    }
}

/// A [`TransitionCaller`] guard.
pub(crate) fn transition_caller() -> TransitionCaller {
    TransitionCaller(())
}

/// Holds every landing `enqueue` right after it takes the repository's
/// lifecycle lock while the guard lives, so a test can cancel the caller
/// there (R4.01 PR 1 review: the request lock must outlive the handler).
static LANDING_ENQUEUE_HOLD: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

/// Taken when a landing enqueue reaches [`hold_landing_enqueue`]'s hold.
static LANDING_ENQUEUE_REACHED: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(0);

/// Holds every landing enqueue in its spawned task while the guard lives.
pub async fn hold_landing_enqueue() -> tokio::sync::RwLockWriteGuard<'static, ()> {
    LANDING_ENQUEUE_HOLD.write().await
}

/// Waits until a landing enqueue reaches [`hold_landing_enqueue`]'s hold.
pub async fn landing_enqueue_reached() {
    let _permit = LANDING_ENQUEUE_REACHED
        .acquire()
        .await
        .expect("the semaphore is never closed");
}

/// Holds a landing enqueue while a test holds [`hold_landing_enqueue`].
pub(crate) async fn landing_enqueue_step() {
    if LANDING_ENQUEUE_HOLD.try_read().is_ok() {
        return;
    }
    LANDING_ENQUEUE_REACHED.add_permits(1);
    let _held = LANDING_ENQUEUE_HOLD.read().await;
}

/// The `landing_requests` rows of `repo`, oldest first, for tests that check
/// the request ids a landing recorded (R4.01 PR 1).
pub fn landing_requests(
    state: &crate::daemon::AppState,
    repo: &str,
) -> Vec<crate::db::LandingRequestRow> {
    state
        .db
        .with(|conn| {
            let mut stmt = conn.prepare(
                "SELECT request_caller, request_id, repo_id, workspace, revision, commit_id,
                   landing_id, created_at
                 FROM landing_requests WHERE repo_id = ?1
                 ORDER BY created_at, request_id",
            )?;
            let rows = stmt
                .query_map([repo], |row| {
                    Ok(crate::db::LandingRequestRow {
                        caller: row.get(0)?,
                        request_id: row.get(1)?,
                        repo_id: row.get(2)?,
                        workspace: row.get(3)?,
                        revision: row.get(4)?,
                        commit_id: row.get(5)?,
                        landing_id: row.get(6)?,
                        created_at: crate::model::Timestamp(row.get(7)?),
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .expect("the test database is open")
}

/// Unmounts everything under `path`, deepest first: the overlay workspaces
/// and store bind mounts a stopped or killed daemon leaves behind (ADR 0016;
/// R1.18 found that a stopped daemon's directory cannot be removed
/// otherwise).
pub fn unmount_under(path: &Path) {
    unmount_below(path, true);
}

/// [`unmount_under`], leaving a mount at `path` itself unless `itself`.
pub fn unmount_below(path: &Path, itself: bool) {
    let Ok(path) = std::fs::canonicalize(path) else {
        return;
    };
    let Ok(mounts) = std::fs::read_to_string("/proc/self/mounts") else {
        return;
    };
    let mut under: Vec<(String, String)> = mounts
        .lines()
        .filter_map(|line| {
            let mut fields = line.split(' ');
            let (point, fstype) = (fields.nth(1)?, fields.next()?);
            (Path::new(point).starts_with(&path) && (itself || Path::new(point) != path))
                .then(|| (point.to_owned(), fstype.to_owned()))
        })
        .collect();
    under.sort_by_key(|(point, _)| std::cmp::Reverse(point.len()));
    for (point, fstype) in under {
        let (program, args) = if fstype.starts_with("fuse") {
            ("fusermount3", ["-uz", point.as_str()])
        } else {
            ("umount", ["-l", point.as_str()])
        };
        // Best effort: a failure leaves the directory for the OS to clean.
        let _ = Command::new(program).args(args).output();
    }
}

/// A temporary directory that unmounts every mount under it and then removes
/// it (#690): overlay workspaces stay mounted after their daemon stops
/// (ADR 0016).
#[derive(Debug)]
pub struct TestDir(TempDir);

impl TestDir {
    /// A new one in [`short_tmp`], so that a socket path under it fits.
    pub fn create() -> TestDir {
        TestDir(
            tempfile::Builder::new()
                .prefix("reef-")
                .tempdir_in(short_tmp())
                .expect("create a temporary directory"),
        )
    }

    /// The directory's path.
    pub fn path(&self) -> &Path {
        self.0.path()
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        unmount_under(self.0.path());
    }
}

/// Which object backend a test's fixture runs on (R4.03 PR 7, ADR 0128
/// decision 6): the same parameter the reef-lib tests use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TestBackend {
    /// jj's internal git backend.
    Git,
    /// `reef_lib::jj::ReefBackend`.
    Reef,
}

/// The backend git-only tests run on: tests that need git's own object store,
/// the `git` or `jj` CLI, or colocated git refs run on this backend only
/// (ADR 0128 decisions 6 and 17). Pin a git-only test with this named marker.
pub const GIT_ONLY: TestBackend = TestBackend::Git;

impl TestBackend {
    /// Both backends, git first.
    pub const ALL: [TestBackend; 2] = [TestBackend::Git, TestBackend::Reef];

    /// Prints the backend before a test body runs, so a failure in stderr
    /// names which backend broke.
    #[allow(
        clippy::print_stderr,
        reason = "a failing test names the backend it ran on"
    )]
    pub fn announce(self) {
        eprintln!("running on {self:?}");
    }

    /// Initializes a repository at `root` with this backend.
    pub fn init(
        self,
        root: &Path,
        settings: &reef_lib::jj::UserSettings,
    ) -> Result<Repo, reef_lib::jj::InitError> {
        match self {
            TestBackend::Git => pollster::block_on(Repo::init_internal_git(root, settings)),
            TestBackend::Reef => pollster::block_on(Repo::init_reef(root, settings)),
        }
    }
}

/// A running daemon with its own state directory and a connected client.
#[derive(Debug)]
pub struct TestDaemon {
    /// The daemon.
    pub handle: DaemonHandle,
    /// A client connected to it.
    pub client: Client,
    /// The temporary directory holding `state/`, the daemon's state
    /// directory, and `repo/` for [`TestDaemon::with_synthetic_repo`].
    /// Unmounted and removed on drop.
    pub tmp: TestDir,
    /// The configuration it was started with.
    pub config: Config,
}

/// The guard git runs under in tests: this crate's test binary, or `reef`
/// where a test run built that instead, both beside the test's own.
pub fn test_git_guard() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let target = exe.parent()?.parent()?;
    ["reef-test-git-guard", "reef"]
        .iter()
        .map(|name| target.join(name))
        .find(|path| path.is_file())
}

impl TestDaemon {
    /// Starts a daemon on a fresh state directory. Needs a multi-threaded
    /// runtime (`#[tokio::test(flavor = "multi_thread")]`).
    pub async fn start() -> TestDaemon {
        TestDaemon::start_with(|_| {}).await
    }

    /// [`TestDaemon::start`] with the default configuration changed by
    /// `configure` first, such as shorter watcher intervals.
    pub async fn start_with(configure: impl FnOnce(&mut Config)) -> TestDaemon {
        let tmp = TestDir::create();
        let paths = Paths::in_state_dir(&tmp.path().join("state")).expect("resolve paths");
        let mut config = Config::with_defaults(paths);
        // No timed GC partway through a long test; a test turns it on.
        config.file.gc.interval = Duration::ZERO;
        // No background indexing unless a test asks: timing tests must not
        // share the CPU with a first index (R2.14).
        config.file.symbols.background = false;
        // Serve the placeholder through the full gate: the web listener's
        // tests run on builds without the app (R2.18).
        config.web.assets_built = true;
        // No floor and no budget unless a test asks (#272): a machine's
        // free space must not decide another test's outcome, nor a CI
        // runner's refuse its creates.
        config.file.disk.floor = crate::config::DiskAmount::Bytes(crate::config::ByteSize(0));
        config.file.disk.budget = crate::config::DiskAmount::Bytes(crate::config::ByteSize(0));
        config.git_guard = test_git_guard();
        configure(&mut config);
        let handle = Daemon::start(config.clone())
            .await
            .expect("start the daemon");
        let client = Client::connect(handle.socket_path())
            .await
            .expect("connect to the daemon");
        TestDaemon {
            handle,
            client,
            tmp,
            config,
        }
    }

    /// Starts a daemon and generates a `preset` synthetic tree at
    /// `<tmp>/repo`, made a jj repository, snapshotted once, and registered
    /// with the daemon. Returns the repository root (canonical) and its
    /// registration.
    pub async fn with_synthetic_repo(preset: Preset) -> (TestDaemon, SyntheticRepo) {
        TestDaemon::with_synthetic_repo_and(preset, |_| {}).await
    }

    /// [`TestDaemon::with_synthetic_repo`] on `backend`.
    pub async fn with_synthetic_repo_on(
        backend: TestBackend,
        preset: Preset,
    ) -> (TestDaemon, SyntheticRepo) {
        TestDaemon::with_synthetic_repo_and_on(backend, preset, |_| {}).await
    }

    /// [`TestDaemon::with_synthetic_repo_and`] on `backend`.
    pub async fn with_synthetic_repo_and_on(
        backend: TestBackend,
        preset: Preset,
        configure: impl FnOnce(&mut Config),
    ) -> (TestDaemon, SyntheticRepo) {
        let daemon = TestDaemon::start_with(configure).await;
        let root = daemon.tmp.path().join("repo");
        let at = root.clone();
        tokio::task::spawn_blocking(move || init_synthetic_repo_on(&at, preset, backend))
            .await
            .expect("generate the synthetic repository");
        let registered = daemon
            .client
            .register_repository(&root, IfNotJj::Fail)
            .await
            .expect("register the synthetic repository");
        let repository = registered.repository.expect("a repository in the response");
        let repo = SyntheticRepo {
            root: std::fs::canonicalize(&root).expect("resolve the repository root"),
            id: repository.id,
        };
        (daemon, repo)
    }

    /// [`TestDaemon::with_synthetic_repo`] on a daemon started with
    /// [`TestDaemon::start_with`], on the git-only backend marker
    /// [`GIT_ONLY`].
    pub async fn with_synthetic_repo_and(
        preset: Preset,
        configure: impl FnOnce(&mut Config),
    ) -> (TestDaemon, SyntheticRepo) {
        TestDaemon::with_synthetic_repo_and_on(GIT_ONLY, preset, configure).await
    }

    /// The daemon's state directory.
    pub fn state_dir(&self) -> &Path {
        &self.config.paths.state_dir
    }

    /// Stops the daemon and starts a new one on the same state directory
    /// and configuration, with a new client.
    pub async fn restart(self) -> TestDaemon {
        let TestDaemon {
            handle,
            client,
            tmp,
            config,
        } = self;
        drop(client);
        handle.shutdown();
        handle.join().await.expect("the daemon stops cleanly");
        let handle = Daemon::start(config.clone())
            .await
            .expect("restart the daemon");
        let client = Client::connect(handle.socket_path())
            .await
            .expect("connect to the restarted daemon");
        TestDaemon {
            handle,
            client,
            tmp,
            config,
        }
    }

    /// Shuts the daemon down and waits for it to stop.
    pub async fn stop(self) {
        self.handle.shutdown();
        self.handle.join().await.expect("the daemon stops cleanly");
    }

    /// Shuts the daemon down and waits for it to stop, keeping its
    /// temporary directory, so a test can change the state directory with
    /// no daemon running (R1.18's restore) and [`StoppedDaemon::start`] one
    /// there again.
    pub async fn stop_keeping(self) -> StoppedDaemon {
        let TestDaemon {
            handle,
            client,
            tmp,
            config,
        } = self;
        drop(client);
        handle.shutdown();
        handle.join().await.expect("the daemon stops cleanly");
        StoppedDaemon { tmp, config }
    }
}

/// A [`TestDaemon`] stopped by [`TestDaemon::stop_keeping`].
#[derive(Debug)]
pub struct StoppedDaemon {
    /// The temporary directory, as [`TestDaemon::tmp`].
    pub tmp: TestDir,
    /// The configuration it ran with.
    pub config: Config,
}

impl StoppedDaemon {
    /// Starts a daemon on the same state directory and configuration.
    pub async fn start(self) -> TestDaemon {
        let StoppedDaemon { tmp, config } = self;
        let handle = Daemon::start(config.clone())
            .await
            .expect("start the daemon again");
        let client = Client::connect(handle.socket_path())
            .await
            .expect("connect to the daemon");
        TestDaemon {
            handle,
            client,
            tmp,
            config,
        }
    }
}

/// A synthetic repository registered with a [`TestDaemon`].
#[derive(Clone, Debug)]
pub struct SyntheticRepo {
    /// Its root, canonical.
    pub root: PathBuf,
    /// Its repo id, as the daemon returned it.
    pub id: String,
}

/// Generates a `preset` tree at `root` (seed 7), makes it a jj repository
/// on [`GIT_ONLY`], and snapshots it once.
pub fn init_synthetic_repo(root: &Path, preset: Preset) {
    init_synthetic_repo_on(root, preset, GIT_ONLY);
}

/// [`init_synthetic_repo`] on `backend`.
pub fn init_synthetic_repo_on(root: &Path, preset: Preset, backend: TestBackend) {
    synth::generate(root, &Spec::preset(preset), 7, false).expect("generate the tree");
    let mut repo = backend
        .init(root, &test_settings())
        .expect("create the jj repository");
    pollster::block_on(repo.snapshot("snapshot")).expect("snapshot the tree");
}

/// jj settings for test repositories.
pub fn test_settings() -> reef_lib::jj::UserSettings {
    user_settings_with_max_new_file_size(
        &Identity {
            name: "Reef Test".into(),
            email: "reef-test@example.com".into(),
        },
        MAX_NEW_FILE_SIZE,
    )
    .expect("build jj settings")
}

/// `/tmp` on macOS, where `$TMPDIR` (`/var/folders/...`) makes socket paths
/// too long for `sockaddr_un`; the usual temporary directory elsewhere.
pub fn short_tmp() -> PathBuf {
    let tmp = Path::new("/tmp");
    if cfg!(target_os = "macos") && tmp.is_dir() {
        tmp.to_owned()
    } else {
        std::env::temp_dir()
    }
}

/// The Web Push sender's test surface (R3.40, ADR 0119). The sender's own
/// module is the crate's, so a test reaches it here: a transport whose
/// resolver and roots it chooses, and the two ways to a row without a phone.
pub mod push {
    use std::net::IpAddr;
    use std::sync::Arc;

    use crate::AppState;
    use crate::db::push::NewPushRow;
    use crate::outbound::transport_for_test;

    /// Resolves a host to the addresses a test wants.
    pub type TestResolver = Arc<dyn Fn(&str) -> Vec<IpAddr> + Send + Sync>;

    /// A test's transport: the resolver, the roots its server's CA signs
    /// with, and the loopback address and port it may reach.
    pub struct TestTransport {
        /// Resolves a host to the addresses the test wants.
        pub resolver: TestResolver,
        /// The roots the test's server's CA signs with.
        pub roots: Arc<rustls::ClientConfig>,
        /// Whether the guard accepts the test server on loopback.
        pub allow_private: bool,
        /// The test server's port.
        pub port: u16,
    }

    /// Sends every push through `transport`.
    pub fn set_transport(state: &Arc<AppState>, transport: TestTransport) {
        state.push.set_transport(transport_for_test(
            transport.resolver,
            transport.roots,
            transport.allow_private,
            transport.port,
        ));
    }

    /// Starts the sender, or wakes the one that runs.
    pub fn start(state: &Arc<AppState>) {
        state.push.ensure_running(state);
    }

    /// Wakes the sender.
    pub fn wake(state: &Arc<AppState>) {
        state.push.wake();
    }

    /// How many passes the sender has made: a test that says a wait no row
    /// needs does not keep it busy reads this before and after.
    pub fn passes(state: &Arc<AppState>) -> u64 {
        state.push.passes()
    }

    /// The e2e fixture's push transport (R3.40, #668): when
    /// `REEF_TEST_PUSH_CA` names a CA certificate and `REEF_TEST_PUSH_PORT`
    /// a port, every push resolves to loopback and connects to that port
    /// trusting that CA, so the fixture's TLS server sees the daemon's
    /// request. No-op without both variables; only compiled with the
    /// `testing` feature.
    pub fn install_test_transport(state: &Arc<AppState>) -> Result<(), String> {
        let (Ok(ca), Ok(port)) = (
            std::env::var("REEF_TEST_PUSH_CA"),
            std::env::var("REEF_TEST_PUSH_PORT"),
        ) else {
            return Ok(());
        };
        let text = std::fs::read_to_string(&ca)
            .map_err(|error| format!("cannot read REEF_TEST_PUSH_CA {ca}: {error}"))?;
        let der = reef_evidence::keys::pem_decode(&text, "CERTIFICATE")
            .map_err(|error| format!("cannot read a certificate from {ca}: {error}"))?;
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(rustls::pki_types::CertificateDer::from(der.to_vec()))
            .map_err(|error| format!("cannot trust the certificate in {ca}: {error}"))?;
        let roots = reef_client::http::config(roots)?;
        let port: u16 = port
            .parse()
            .map_err(|error| format!("REEF_TEST_PUSH_PORT is not a port: {error}"))?;
        set_transport(
            state,
            TestTransport {
                resolver: Arc::new(|_| vec![IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)]),
                roots,
                allow_private: true,
                port,
            },
        );
        Ok(())
    }

    /// Stores a subscription as `SubscribePush` would, without the welcome:
    /// a test's way to a row.
    pub fn subscribe(
        state: &Arc<AppState>,
        token_id: &str,
        endpoint: &str,
        p256dh: Vec<u8>,
        auth: Vec<u8>,
    ) -> Result<(), String> {
        let key = state.push.vapid(state).map_err(|error| error.to_string())?;
        state
            .db
            .upsert_push_subscription(&NewPushRow {
                token_id: token_id.to_owned(),
                endpoint: endpoint.to_owned(),
                p256dh,
                auth,
                vapid_key: key.fingerprint().to_owned(),
            })
            .map(drop)
            .map_err(|error| error.to_string())
    }

    /// A device's push status, as `GetPushStatus` answers it.
    pub fn status(
        state: &Arc<AppState>,
        token_id: &str,
    ) -> Result<reef_api::v1::GetPushStatusResponse, String> {
        state
            .push
            .status(state, token_id)
            .map_err(|error| error.to_string())
    }
}

/// The webhook sender's test surface (R3.46). The sender's module is the
/// crate's, so a test reaches it here: a transport whose resolver and roots
/// it chooses, a way to make waiting rows due without sleeping, and a view
/// of the delivery rows and passes.
pub mod webhooks {
    use std::sync::Arc;

    use super::push::TestTransport;
    use crate::AppState;
    use crate::db::WebhookDeliveryRow;
    use crate::outbound::transport_for_test;

    /// Sends every attempt through `transport`.
    pub fn set_transport(state: &Arc<AppState>, transport: TestTransport) {
        state.webhooks.set_transport(transport_for_test(
            transport.resolver,
            transport.roots,
            transport.allow_private,
            transport.port,
        ));
    }

    /// Wakes the sender.
    pub fn wake(state: &Arc<AppState>) {
        state.webhooks.wake();
    }

    /// Makes every waiting row due now and wakes the sender, once any
    /// attempt in flight has finished.
    pub async fn make_due(state: &Arc<AppState>) {
        let made = state
            .webhooks
            .between_attempts(|| state.db.make_webhook_deliveries_due())
            .await;
        if let Err(error) = made {
            tracing::warn!(error = %reef_lib::error::ErrorChain(&error), "cannot make webhook deliveries due");
        }
        state.webhooks.wake();
    }

    /// Every delivery row, oldest first.
    pub fn deliveries(state: &Arc<AppState>) -> Vec<WebhookDeliveryRow> {
        state.db.all_webhook_deliveries().unwrap_or_default()
    }

    /// How many passes the sender has made: a test that says an idle sender
    /// costs nothing reads this before and after.
    pub fn passes(state: &Arc<AppState>) -> u64 {
        state.webhooks.passes()
    }
}
