//! One thread per registered repository (ADR 0012).
//!
//! jj-lib's futures are not `Send` and do blocking I/O (ADR 0008), so no jj
//! work runs on tokio's workers. Each repository gets a dedicated
//! [`std::thread`] owning a [`RepoHead`]: the user's default workspace loaded
//! at head. Every jj transaction, reload, ref import, and GC of that
//! repository runs there, as a job sent through a [`RepoHandle`]. Jobs run one
//! at a time in the order sent, which makes the thread the repository's write
//! lock: [`RepoHandle::pause`] holds it for a backup (R1.18).
//!
//! What crosses threads is ids, plain structs, and [`Arc<ReadonlyRepo>`],
//! which is `Send + Sync`; the assertion at the bottom of this file turns a
//! jj-lib bump that breaks that into a compile error.

use std::collections::HashMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use futures::future::LocalBoxFuture;
use reef_lib::error::{Classify, ErrorKind};
use reef_lib::jj::{
    BackendKind, CheckedTrees, GcError, GcOutcome, OpenError, ReadonlyRepo, Repo, UserSettings,
};
use tokio::sync::oneshot;

use crate::model::{RepoId, RepositoryRecord};
use crate::subscribe::OpEvents;

mod exclude;
mod registry;
mod thread;

pub use registry::{GitImport, OwnerPolicy, RegisterError, Registered};
use thread::{Message, RepoThread};

/// A repository as its thread holds it.
pub struct RepoHead {
    /// The repository's id.
    pub id: RepoId,
    /// The root of the user's own workspace.
    pub root: PathBuf,
    /// Whether jj and git share the working copy.
    pub colocated: bool,
    /// The jj settings every operation on this repository is written with.
    pub settings: UserSettings,
    /// The user's `default` workspace, loaded at head.
    pub repo: Repo,
    /// Trees [`Repo::check_tree_names`] found readable (RX.01).
    pub checked_trees: CheckedTrees,
    dirty: bool,
    /// Why the next reload opens the repository afresh rather than
    /// reloading it, if it does.
    reopen: Option<Reopen>,
    /// How many times the repository was reopened on a new store; shared
    /// with every [`RepoHandle`].
    generation: Arc<AtomicU64>,
    /// The loaded store's object backend, shared with every [`RepoHandle`]
    /// so reads do not queue behind the thread's jobs.
    backend_kind: Arc<AtomicU8>,
    /// Told after every job that moved the head (R2.09).
    events: Option<Arc<OpEvents>>,
}

impl RepoHead {
    /// The repository as loaded, to hand to other threads.
    pub fn readonly(&self) -> Arc<ReadonlyRepo> {
        self.repo.readonly()
    }

    /// Reloads [`RepoHead::repo`] at the head operation; after a panicked
    /// job, or a GC that left the store stale, opens the repository afresh
    /// instead.
    pub async fn reload(&mut self) -> Result<(), OpenError> {
        if let Some(reason) = self.reopen {
            // A reload keeps the store, and with it a lock a panic poisoned
            // (its git backend's mutex, RX.01) or the pack indexes a GC's
            // `git gc` replaced (#289). A new store has neither.
            // A Reef cache may still hold a snapshot's buffered objects:
            // flush them so the new instance sees every object (ADR 0128
            // decisions 8 and 9).
            if let Some(cache) = self.repo.reef_cache()
                && let Err(error) = cache.flush()
            {
                tracing::error!(
                    repo = %self.id,
                    error = %reef_lib::error::ErrorChain(&error),
                    "cannot flush the Reef object cache before reopening the repository"
                );
            }
            self.repo = Repo::open(&self.root, &self.settings).await?;
            self.backend_kind
                .store(backend_kind_u8(self.repo.backend_kind()), Ordering::Relaxed);
            self.reopen = None;
            self.generation.fetch_add(1, Ordering::Relaxed);
            tracing::info!(repo = %self.id, reason = reason.as_str(), "repository reopened");
        } else {
            self.repo.reload_at_head().await?;
        }
        self.dirty = false;
        Ok(())
    }

    /// Records that the store has no room for the packs now there: the
    /// next [`RepoHead::reload`] reopens the repository on one that has.
    pub(crate) fn note_packs_outgrown(&mut self) {
        self.dirty = true;
        self.reopen = Some(Reopen::Packs);
    }

    /// How many times the repository has been reopened on a new store,
    /// after a panicked job (#63), a GC (#289) or more packs than its store
    /// holds. A [`Repo`] opened from [`RepoHead::repo`] shares its store, so
    /// one opened at an earlier generation may hold a store a panic poisoned,
    /// or one that skips writing an object `git gc` pruned.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    /// Whether a job panicked or a GC left the store stale, and the reopen
    /// after it has not succeeded yet; [`RepoHead::refresh`] retries it.
    pub fn reopen_pending(&self) -> bool {
        self.reopen.is_some()
    }

    /// Records that the current job panicked: the thread reopens the
    /// repository when it returns.
    pub(super) fn note_panicked(&mut self) {
        self.dirty = true;
        self.reopen = Some(Reopen::Panicked);
    }

    /// Records how the current job's GC of [`RepoHead::repo`] ended.
    /// [`Repo::gc_with`] reopens it on a new store once `git gc` has run
    /// (#289); when it did not (the GC failed, or the reopen did), the
    /// thread reopens it when the job returns. Either way the generation
    /// moves, and the workspaces' handles, opened on the old store,
    /// reopen at their next scan.
    pub fn note_gc(&mut self, outcome: &Result<GcOutcome, GcError>) {
        if matches!(outcome, Ok(outcome) if outcome.reopened) {
            self.generation.fetch_add(1, Ordering::Relaxed);
        } else {
            self.dirty = true;
            self.reopen = Some(Reopen::Gc);
        }
    }

    /// The repository at head, reloading first if anything (the `jj` CLI,
    /// another process) has written an operation since the last load.
    /// Clears a pending reload either way.
    pub async fn refresh(&mut self) -> Result<Arc<ReadonlyRepo>, OpenError> {
        if self.dirty || self.reopen.is_some() {
            self.reload().await?;
        } else {
            self.repo.reload_if_moved().await?;
        }
        Ok(self.readonly())
    }

    /// Makes `repo`, the result of a transaction this job committed on
    /// [`RepoHead::readonly`], the head, without reloading. Operations other
    /// processes wrote meanwhile are merged by the next
    /// [`RepoHead::refresh`].
    pub fn adopt(&mut self, repo: Arc<ReadonlyRepo>) {
        self.repo.set_head(repo);
        self.dirty = self.reopen.is_some();
    }

    /// Records that the current job committed an operation, possibly
    /// through another [`Repo`] or a transaction on [`RepoHead::readonly`].
    /// The thread reloads at head when the job returns, so the next job
    /// starts from the new operation.
    pub fn note_committed(&mut self) {
        self.dirty = true;
    }

    /// Where the head is: the loaded operation and the generation.
    pub(super) fn position(&self) -> (reef_lib::jj::OperationIdHex, u64) {
        (
            reef_lib::jj::oplog::op_id_of(&self.repo.readonly()),
            self.generation(),
        )
    }

    /// Tells subscriptions a rewrite of the log (GC) begins; the guard
    /// ends it when dropped, after
    /// [`crate::subscribe::events::Rewrite::moved_to`] if the op heads
    /// moved. `None` without subscriptions to tell.
    pub fn begin_rewrite(&self) -> Option<crate::subscribe::events::Rewrite> {
        let events = self.events.as_ref()?;
        Some(events.rewrite(self.id))
    }

    /// Wakes subscriptions when the head moved from `before`: a job or
    /// the reload after it recorded, merged, or loaded an operation, or
    /// the repository was reopened.
    pub(super) fn notify_if_moved(&self, before: &(reef_lib::jj::OperationIdHex, u64)) {
        if let Some(events) = &self.events
            && self.position() != *before
        {
            events.moved(self.id, self.readonly());
        }
    }
}

/// Why [`RepoHead::reload`] opens the repository afresh.
#[derive(Clone, Copy, Debug)]
enum Reopen {
    Panicked,
    Gc,
    Packs,
}

impl Reopen {
    fn as_str(self) -> &'static str {
        match self {
            Reopen::Panicked => "panicked_job",
            Reopen::Gc => "gc",
            Reopen::Packs => "packs",
        }
    }
}

/// Failure to run a job on a repository thread.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RepoThreadError {
    /// The thread has stopped, or stopped before running the job: the
    /// repository was closed or the daemon is shutting down.
    #[error("repository {id} is closed")]
    Closed {
        /// The repository.
        id: RepoId,
    },
    /// The job panicked. The thread survives and reopens the repository.
    #[error("a job on repository {id} panicked")]
    Panicked {
        /// The repository.
        id: RepoId,
    },
}

impl Classify for RepoThreadError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::Closed { .. } => ErrorKind::Unavailable,
            Self::Panicked { .. } => ErrorKind::Internal,
        }
    }
}

/// Failure to open a repository's thread.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RegistryError {
    /// The thread could not be created.
    #[error("start the thread for repository {id}")]
    Spawn {
        /// The repository.
        id: RepoId,
        /// The underlying error.
        #[source]
        source: std::io::Error,
    },
    /// The repository could not be loaded.
    #[error("open repository {id} at {}", root.display())]
    Open {
        /// The repository.
        id: RepoId,
        /// Its registered root.
        root: PathBuf,
        /// The underlying error.
        #[source]
        source: OpenError,
    },
}

impl Classify for RegistryError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::Spawn { .. } => ErrorKind::Internal,
            Self::Open { source, .. } => source.kind(),
        }
    }
}

/// `BackendKind` as the byte an [`AtomicU8`] holds.
fn backend_kind_u8(kind: BackendKind) -> u8 {
    match kind {
        BackendKind::Git => 0,
        BackendKind::Reef => 1,
    }
}

/// The inverse of [`backend_kind_u8`].
fn backend_kind_from_u8(byte: u8) -> BackendKind {
    if byte == 1 {
        BackendKind::Reef
    } else {
        BackendKind::Git
    }
}

/// Sends jobs to one repository's thread. Cheap to clone.
#[derive(Clone, Debug)]
pub struct RepoHandle {
    id: RepoId,
    tx: std::sync::mpsc::Sender<Message>,
    generation: Arc<AtomicU64>,
    backend_kind: Arc<AtomicU8>,
}

impl RepoHandle {
    /// The repository.
    pub fn id(&self) -> RepoId {
        self.id
    }

    /// [`RepoHead::generation`], read without a job: it may lag a reopen
    /// the thread is making.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    /// The loaded store's object backend (ADR 0128 decision 12), read
    /// without a job so list and status reads never wait behind a snapshot.
    pub fn backend_kind(&self) -> BackendKind {
        backend_kind_from_u8(self.backend_kind.load(Ordering::Relaxed))
    }

    /// Runs `f` on the repository thread after every job sent before it,
    /// and returns its result.
    pub fn call<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut RepoHead) -> T + Send + 'static,
    ) -> impl Future<Output = Result<T, RepoThreadError>> + Send + 'static {
        let id = self.id;
        let (reply, result) = oneshot::channel();
        let mark = crate::old_ids::Mark::current();
        let job = Box::new(move |head: &mut RepoHead| {
            let (outcome, used) = mark.run(|| {
                crate::work::on_thread(|| {
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(head)))
                })
            });
            let outcome = outcome.map_err(|_| {
                tracing::error!(repo = %id, "repository job panicked");
                head.note_panicked();
                RepoThreadError::Panicked { id }
            });
            // The caller may have stopped waiting; the job ran either way.
            let _ = reply.send((outcome, used));
        });
        let sent = self.tx.send(Message::Job(job));
        async move {
            sent.map_err(|_| RepoThreadError::Closed { id })?;
            let (outcome, used) = result.await.map_err(|_| RepoThreadError::Closed { id })?;
            crate::work::count(used);
            outcome
        }
    }

    /// Runs the future `f` returns on the repository thread, driving it with
    /// `pollster::block_on`: jj-lib's futures are not `Send` and cannot run
    /// on tokio. Otherwise as [`RepoHandle::call`].
    pub fn call_async<T, F>(
        &self,
        f: F,
    ) -> impl Future<Output = Result<T, RepoThreadError>> + Send + 'static
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut RepoHead) -> LocalBoxFuture<'a, T> + Send + 'static,
    {
        self.call(move |head| pollster::block_on(f(head)))
    }

    /// Marks the repository for reopening, as a panicked job does: a read
    /// that panicked off the thread (R2.02) may have poisoned a lock in the
    /// store it shares. Sent as a job; does not wait.
    pub fn reopen_after_panic(&self) {
        // The job runs whether or not anyone waits for its reply.
        drop(self.call(RepoHead::note_panicked));
    }

    /// Pauses the thread after the jobs already sent, until at most `max`
    /// from now (time spent waiting for those jobs counts against `max`):
    /// the returned future resolves once they have run and the thread is
    /// blocked. Jobs sent meanwhile wait. Dropping the [`PauseGuard`]
    /// resumes the thread; after `max` it resumes by itself with a warning.
    pub async fn pause(&self, max: Duration) -> Result<PauseGuard, RepoThreadError> {
        let id = self.id;
        let (resume, resumed) = std::sync::mpsc::channel();
        let (paused_tx, paused) = oneshot::channel();
        self.tx
            .send(Message::Pause {
                resumed,
                until: Instant::now() + max,
                paused: paused_tx,
            })
            .map_err(|_| RepoThreadError::Closed { id })?;
        paused.await.map_err(|_| RepoThreadError::Closed { id })?;
        Ok(PauseGuard { _resume: resume })
    }
}

/// Holds a repository thread paused; see [`RepoHandle::pause`].
#[must_use = "dropping the guard resumes the thread at once"]
#[derive(Debug)]
pub struct PauseGuard {
    // Dropping the sender disconnects the channel the thread waits on.
    _resume: std::sync::mpsc::Sender<()>,
}

/// The repository threads, by repository id.
#[derive(Debug, Default)]
pub struct RepoRegistry {
    threads: Mutex<HashMap<RepoId, RepoThread>>,
    /// Threads closed by [`RepoRegistry::close`], joined by
    /// [`RepoRegistry::close_all`].
    closed: Mutex<Vec<RepoThread>>,
    /// Held for the whole of each [`RepoRegistry::register`].
    register_turn: Mutex<()>,
    /// Whose repositories [`RepoRegistry::register`] accepts (RX.01, S-02).
    owners: OwnerPolicy,
    /// Told of every repository opened and closed, and by each thread of
    /// every move of its head (R2.09).
    events: Option<Arc<OpEvents>>,
}

impl RepoRegistry {
    /// An empty registry, accepting repositories owned by the daemon's
    /// user ([`OwnerPolicy::from_env`] without `allow_foreign_owner`).
    pub fn new() -> RepoRegistry {
        RepoRegistry::default()
    }

    /// An empty registry accepting the repositories `owners` does.
    pub fn with_owners(owners: OwnerPolicy) -> RepoRegistry {
        RepoRegistry {
            owners,
            ..RepoRegistry::default()
        }
    }

    /// This registry, telling `events` of repositories and their
    /// operations.
    #[must_use]
    pub fn with_events(self, events: Arc<OpEvents>) -> RepoRegistry {
        RepoRegistry {
            events: Some(events),
            ..self
        }
    }

    /// Starts the thread for `record`, which loads the repository's default
    /// workspace at head, and returns its handle once loaded. Returns the
    /// existing handle if the repository is already open.
    ///
    /// Blocks while the repository loads; call it from a blocking context
    /// (`spawn_blocking`) in async code.
    pub fn open(
        &self,
        record: &RepositoryRecord,
        settings: UserSettings,
    ) -> Result<RepoHandle, RegistryError> {
        if let Some(handle) = self.get(record.id) {
            return Ok(handle);
        }
        let thread = RepoThread::spawn(record, settings, self.events.clone())?;
        let mut threads = self.threads.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(existing) = threads.get(&record.id) {
            // Another caller opened it meanwhile; keep theirs.
            let handle = existing.handle.clone();
            drop(threads);
            thread.stop();
            self.lock_closed().push(thread);
            return Ok(handle);
        }
        let handle = thread.handle.clone();
        if let Some(events) = &self.events {
            events.added(record.id, Arc::clone(&thread.tip));
        }
        threads.insert(record.id, thread);
        Ok(handle)
    }

    /// The handle of an open repository.
    pub fn get(&self, id: RepoId) -> Option<RepoHandle> {
        self.threads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&id)
            .map(|thread| thread.handle.clone())
    }

    /// The ids of the open repositories.
    pub fn ids(&self) -> Vec<RepoId> {
        self.threads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .copied()
            .collect()
    }

    /// Stops a repository's thread after the jobs already sent. Jobs sent
    /// later fail with [`RepoThreadError::Closed`]. Does not wait; the
    /// thread is joined by [`RepoRegistry::close_all`].
    pub fn close(&self, id: RepoId) {
        let thread = self
            .threads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        if let Some(thread) = thread {
            if let Some(events) = &self.events {
                events.removed(id);
            }
            thread.stop();
            self.lock_closed().push(thread);
        }
    }

    /// Stops every thread and waits for each to finish its current and
    /// queued jobs. Blocks; run it on a blocking thread.
    pub fn close_all(&self) {
        let open: Vec<_> = self
            .threads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain()
            .map(|(_, thread)| thread)
            .collect();
        for thread in &open {
            thread.stop();
        }
        let closed = std::mem::take(&mut *self.lock_closed());
        for thread in open.into_iter().chain(closed) {
            thread.join();
        }
    }

    fn lock_closed(&self) -> std::sync::MutexGuard<'_, Vec<RepoThread>> {
        self.closed.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The largest `store/type` this daemon reads.
pub(crate) const STORE_TYPE_MAX: usize = 64;

/// The object backend named by `.jj/repo/store/type` under `jj`, if it is a
/// regular file (never a symlink or FIFO) holding `git` or `reef` in at most
/// [`STORE_TYPE_MAX`] bytes. Anything else is refused, so a hostile
/// repository directory cannot block or grow the daemon through this read.
pub(crate) fn read_store_type(jj: &Path) -> Option<BackendKind> {
    let path = jj.join("store").join("type");
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(&path).ok()?;
    if !file.metadata().ok()?.file_type().is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(u64::try_from(STORE_TYPE_MAX).ok()? + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > STORE_TYPE_MAX {
        return None;
    }
    match std::str::from_utf8(&bytes).ok()?.trim() {
        "git" => Some(BackendKind::Git),
        "reef" => Some(BackendKind::Reef),
        _ => None,
    }
}

// `Arc<ReadonlyRepo>` and `MergedTree` cross from repository threads to
// workspace threads (ADR 0012). jj-lib (0.47.0) declares everything inside
// them `Send + Sync`; if a bump stops doing so, this fails to compile.
const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Arc<ReadonlyRepo>>();
    assert_send_sync::<reef_lib::jj::MergedTree>();
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn store_dir() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let jj = tmp.path().join("repo");
        std::fs::create_dir_all(jj.join("store")).unwrap();
        (tmp, jj)
    }

    #[test]
    fn store_type_reads_git_and_reef() {
        let (_tmp, jj) = store_dir();
        std::fs::write(jj.join("store/type"), "git\n").unwrap();
        assert_eq!(read_store_type(&jj), Some(BackendKind::Git));
        std::fs::write(jj.join("store/type"), "reef\n").unwrap();
        assert_eq!(read_store_type(&jj), Some(BackendKind::Reef));
        std::fs::write(jj.join("store/type"), "simple\n").unwrap();
        assert_eq!(read_store_type(&jj), None);
    }

    #[test]
    fn store_type_refuses_a_symlink() {
        let (tmp, jj) = store_dir();
        let target = tmp.path().join("reef-type");
        std::fs::write(&target, "reef\n").unwrap();
        std::os::unix::fs::symlink(&target, jj.join("store/type")).unwrap();
        assert_eq!(read_store_type(&jj), None);
    }

    #[test]
    fn store_type_refuses_an_oversized_file() {
        let (_tmp, jj) = store_dir();
        let mut bytes = b"reef\n".to_vec();
        bytes.resize(STORE_TYPE_MAX + 1, b' ');
        std::fs::write(jj.join("store/type"), bytes).unwrap();
        assert_eq!(read_store_type(&jj), None);
    }

    #[test]
    fn store_type_refuses_a_fifo_without_blocking() {
        let (_tmp, jj) = store_dir();
        let fifo = jj.join("store/type");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(read_store_type(&jj)).unwrap());
        let read = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("store/type FIFO blocked the read");
        assert_eq!(read, None);
    }
}
