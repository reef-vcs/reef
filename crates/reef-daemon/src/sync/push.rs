//! A push of one ref of a Reef-backend repository to a store, with its objects. The
//! attestations about what it adds are saved as owed with it, and sent by the remote's task
//! (`sender`).
//!
//! An object marked `on_store` may later be removed here, so a mark must never say more than
//! the store holds. Only the objects a successful push reached are marked, only while the
//! saved epoch is still the answer's and the remote is not stopped, and only if no one has
//! cleared the cache's marks since before the push's first request (`ClearCount`), in this
//! daemon or in another.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures::FutureExt as _;
use reef_error::{Classify, ErrorChain, ErrorKind};
use reef_evidence::sigstore::TrustedRoot;
use reef_lib::jj::oplog::{OpKind, OpMeta};
use reef_lib::jj::remote_view::{
    BookmarkPush, change_of, plan_bookmark_push, store_push_description,
};
use reef_lib::jj::{BackendKind, OpenError, OperationIdHex};
use reef_objects::ObjectId;
use reef_pack::{CacheError, ClearCount, ObjectCache};
use reef_sync::{
    BoxError, Credential, Position, PositionBook, Push, PushHost, PushId, Pushed, RefKey,
    Repository, Store, SyncError,
};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tracing::Instrument as _;

use super::attest::{self, SentAttestations};
use super::sender::{Context, PUSH_WAIT, Senders, Ticket};
use crate::daemon::AppState;
use crate::db::{Db, DbError, StoreRemoteRow, StoreStop};
use crate::model::{RepoId, Timestamp};
use crate::repo::{RepoHandle, RepoThreadError};
use crate::workspace::ManagerError;

/// How old a staging id is when a push of its ref forgets it: the store drops a bookmark
/// under `reef/push/` after 7 days.
const STAGING_ID_MILLIS: i64 = 8 * 24 * 60 * 60 * 1000;

/// One push.
#[derive(Debug)]
pub struct StorePush {
    /// The repository.
    pub repo: RepoId,
    /// The store remote's name.
    pub remote: String,
    /// The token, with the URL and pin it was given for. Nothing is sent unless they are the
    /// ones the remote was made for.
    pub credential: Credential,
    /// What to push.
    pub target: StorePushTarget,
    /// Who pushes, for the logs here and on the store.
    pub agent: String,
}

/// The ref a push moves.
#[derive(Clone, Debug)]
pub enum StorePushTarget {
    /// The local bookmark, from where the view has the remote's.
    Bookmark {
        /// Its name.
        name: String,
        /// Move it backwards or sideways.
        force: bool,
    },
    /// The change ref of a commit's change.
    Change {
        /// The commit.
        commit: ObjectId,
        /// Where the caller last saw the ref on the store: no view records it.
        expected: Option<ObjectId>,
        /// Move it even where that rewrites no commit of the change.
        force: bool,
    },
}

/// What a push did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorePushed {
    /// The commit the store's ref names.
    pub commit: ObjectId,
    /// The operation that recorded the remote bookmark, when it had to move.
    pub recorded: Option<OperationIdHex>,
    /// What became of the evidence and provenance.
    pub attestations: SentAttestations,
}

/// Why a push failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum StorePushError {
    /// The repository has another object backend.
    #[error("the repository does not use Reef's object backend")]
    NotReef,
    /// The daemon records no store remote of this name.
    #[error("the repository has no store remote {0:?}")]
    NoRemote(String),
    /// The remote was stopped by an earlier push.
    #[error(
        "nothing was sent: pushes to {remote:?} are stopped, since {why}; no command clears this yet"
    )]
    Stopped {
        /// The remote.
        remote: String,
        /// What the store did.
        why: StoreStop,
    },
    /// The daemon's record of the URL and pin the remote was made for is gone or unreadable.
    #[error(
        "nothing was sent: the URL and pin {0:?} was made for are missing or damaged in the daemon's database; no command repairs this yet"
    )]
    NoEndpoint(String),
    /// The token is for another URL or pin than the remote was made for.
    #[error("nothing was sent: the store URL and pin given are not the ones {0:?} was made for")]
    OtherEndpoint(String),
    /// The bookmark cannot be pushed as it is, or the view cannot be read or written.
    #[error("read or record the bookmark")]
    Bookmark(#[source] reef_lib::jj::push::PushError),
    /// The daemon began to shut down.
    #[error(
        "the daemon is shutting down; whether the store has the push is unknown, and pushing again finds out"
    )]
    Stopping,
    /// The push to the store failed.
    #[error("push to the store remote {remote:?}")]
    Push {
        /// The remote.
        remote: String,
        /// The failure.
        #[source]
        source: reef_sync::PushError,
    },
    /// The store showed less than it had, was restored, or answered for another repository.
    /// Every mark is cleared and the remote is stopped.
    #[error("pushes to {remote:?} are now stopped, since {why}; no command clears this yet")]
    NowStopped {
        /// The remote.
        remote: String,
        /// What the store did.
        why: StoreStop,
        /// The failure that showed it.
        #[source]
        source: reef_sync::PushError,
    },
    /// The store no longer vouches for what it held, and the marks could not be cleared, so
    /// the remote is not stopped: the next answer finds it again.
    #[error("this repository's store marks could not be cleared after: {store}")]
    Marks {
        /// What the store answered.
        store: Box<reef_sync::PushError>,
        /// The failure.
        #[source]
        source: CacheError,
    },
    /// The object cache failed.
    #[error("read the object cache")]
    Cache(#[source] CacheError),
    /// The store has the push, and this repository did not record it.
    #[error("the store took the push, but this repository did not record it; push again")]
    Unrecorded(#[source] Box<StorePushError>),
    /// The database failed.
    #[error(transparent)]
    Db(#[from] DbError),
    /// The repository thread failed.
    #[error(transparent)]
    Repo(#[from] RepoThreadError),
    /// The repository is not open.
    #[error(transparent)]
    Manager(#[from] ManagerError),
    /// The repository could not be loaded.
    #[error("load the repository")]
    Load(#[source] OpenError),
    /// The thread for the push could not be started.
    #[error("start the thread for the push")]
    Thread(#[source] std::io::Error),
    /// The push's thread panicked.
    #[error("the push failed on an internal error")]
    Panicked,
}

impl Classify for StorePushError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::NotReef => ErrorKind::Unsupported,
            Self::NoRemote(_) => ErrorKind::NotFound,
            Self::OtherEndpoint(_) => ErrorKind::InvalidArgument,
            Self::Stopped { .. } | Self::NowStopped { .. } => ErrorKind::Conflict,
            Self::Bookmark(error) => error.kind(),
            Self::Unrecorded(error) => error.kind(),
            Self::Stopping => ErrorKind::Unavailable,
            Self::Push { source, .. } => source.kind(),
            Self::Marks { source, .. } | Self::Cache(source) => source.kind(),
            Self::Db(error) => error.kind(),
            Self::Repo(error) => error.kind(),
            Self::Manager(error) => error.kind(),
            Self::Load(error) => error.kind(),
            Self::NoEndpoint(_) | Self::Thread(_) | Self::Panicked => ErrorKind::Internal,
        }
    }
}

/// Where a test can act in the middle of a push.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(feature = "testing"),
    allow(unreachable_pub, reason = "public only to tests")
)]
pub enum PushPoint {
    /// The store answered that the ref is at the commit; nothing is saved of it here.
    Answered,
    /// The view has recorded it; nothing is marked.
    Recorded,
    /// The saved epoch and `stopped` allow the mark, which is not made yet.
    Checked,
    /// The store went back and every mark is cleared; the remote is not yet stopped.
    Cleared,
    /// The view and the marks are written; no attestation is sent.
    Marked,
    /// A remote's task is about to make a pass; ending there, it answers no push.
    #[cfg(feature = "testing")]
    Sending,
}

/// Returns `true` to end the push at that point, as a crash would.
#[cfg(feature = "testing")]
pub(super) type Hook = Arc<dyn Fn(PushPoint) -> bool + Send + Sync>;

/// How far a push got, for a shutdown to answer with.
#[derive(Default)]
struct Progress {
    /// The commit and the operation, once the store has the ref and this repository has
    /// recorded it: from then on the push has succeeded.
    landed: Mutex<Option<(ObjectId, Option<OperationIdHex>)>>,
    attestations: Mutex<SentAttestations>,
}

impl Progress {
    /// What the push did so far, if the ref has landed.
    fn pushed(&self) -> Option<StorePushed> {
        let (commit, recorded) = lock(&self.landed).clone()?;
        Some(StorePushed {
            commit,
            recorded,
            attestations: lock(&self.attestations).clone(),
        })
    }

    /// The answer of a push the daemon's shutdown cuts off.
    fn stopping(&self) -> Result<StorePushed, StorePushError> {
        let mut pushed = self.pushed().ok_or(StorePushError::Stopping)?;
        let problem = &mut pushed.attestations.problem;
        problem.get_or_insert_with(|| "the daemon is shutting down".to_owned());
        Ok(pushed)
    }
}

/// One per ref of a remote, made on first use.
type Turns = Mutex<BTreeMap<(RepoId, String, RefKey), Arc<tokio::sync::Mutex<()>>>>;

/// What the pushes of one daemon share.
#[derive(Default)]
pub struct StorePushes {
    /// Held while a push moves its ref and saves what it owes: two pushes of one ref take
    /// turns (B13).
    turns: Turns,
    /// Send what each remote is owed.
    senders: Arc<Senders>,
    #[cfg(feature = "testing")]
    hook: Mutex<Option<Hook>>,
    #[cfg(feature = "testing")]
    call_budget: Mutex<Option<Duration>>,
    #[cfg(feature = "testing")]
    push_wait: Mutex<Option<Duration>>,
}

impl std::fmt::Debug for StorePushes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorePushes").finish_non_exhaustive()
    }
}

impl StorePushes {
    /// Calls `hook` at each [`PushPoint`] of every push started from now on.
    #[cfg(feature = "testing")]
    pub fn set_hook(&self, hook: impl Fn(PushPoint) -> bool + Send + Sync + 'static) {
        *lock(&self.hook) = Some(Arc::new(hook));
    }

    /// Gives each call of the senders `budget` in place of a minute, from now on.
    #[cfg(feature = "testing")]
    pub fn set_call_budget(&self, budget: Duration) {
        *lock(&self.call_budget) = Some(budget);
    }

    /// Has pushes wait `wait` for their sender in place of two seconds, from now on.
    #[cfg(feature = "testing")]
    pub fn set_push_wait(&self, wait: Duration) {
        *lock(&self.push_wait) = Some(wait);
    }

    /// Whether the task that sends what `remote` of `repo` is owed runs.
    #[cfg(feature = "testing")]
    pub fn sending(&self, repo: RepoId, remote: &str) -> bool {
        self.senders.running(repo, remote)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Pushes one ref of a Reef-backend repository to a store remote, with every object it
/// reaches that the store may lack. The evidence and provenance the remote is owed are sent by
/// a task of the remote's own, which the push waits for a moment: sending them never fails the
/// push, and [`StorePushed::attestations`] says what became of them.
///
/// It runs on a thread of its own: the walk of a large history takes seconds. When the daemon
/// shuts down this returns at once and the thread is left to end with the process: a push whose
/// ref had landed answers with what it had sent, and the next one goes on from there.
///
/// # Errors
///
/// See [`StorePushError`]. Running a failed push again resumes it.
pub async fn push(
    state: &Arc<AppState>,
    request: StorePush,
) -> Result<StorePushed, StorePushError> {
    let handle = state.manager.handle(request.repo)?;
    if handle.backend_kind() != BackendKind::Reef {
        return Err(StorePushError::NotReef);
    }
    let key = match &request.target {
        StorePushTarget::Bookmark { name, .. } => RefKey::Bookmark(name.clone()),
        StorePushTarget::Change { commit, .. } => {
            let commit = *commit;
            let change = handle
                .call_async(move |head| {
                    async move {
                        head.refresh().await.map_err(StorePushError::Load)?;
                        change_of(&head.repo.readonly(), commit)
                            .await
                            .map_err(StorePushError::Bookmark)
                    }
                    .boxed_local()
                })
                .await??;
            RefKey::ChangeId(change.as_str().to_owned())
        }
    };
    let pushes = &state.store_pushes;
    let turn = Arc::clone(
        lock(&pushes.turns)
            .entry((request.repo, request.remote.clone(), key.clone()))
            .or_default(),
    );
    let shutdown = state.shutdown.clone();
    let turn = tokio::select! {
        turn = turn.lock_owned() => turn,
        () = shutdown.cancelled() => return Err(StorePushError::Stopping),
    };
    let job = Job {
        db: Arc::clone(&state.db),
        handle,
        create_lock: state.manager.repo_lock(request.repo),
        sigstore: state.identity.keyless_root(),
        senders: Arc::clone(&pushes.senders),
        shutdown: shutdown.clone(),
        progress: Arc::default(),
        #[cfg(feature = "testing")]
        hook: lock(&pushes.hook).clone(),
        #[cfg(feature = "testing")]
        budget: lock(&pushes.call_budget).unwrap_or(attest::CALL_BUDGET),
        #[cfg(not(feature = "testing"))]
        budget: attest::CALL_BUDGET,
        #[cfg(feature = "testing")]
        push_wait: lock(&pushes.push_wait).unwrap_or(PUSH_WAIT),
        #[cfg(not(feature = "testing"))]
        push_wait: PUSH_WAIT,
        key,
        request,
    };
    let (done, outcome) = oneshot::channel();
    let span = tracing::info_span!("store_push", repo = %job.request.repo);
    let stop = shutdown.clone();
    let progress = Arc::clone(&job.progress);
    std::thread::Builder::new()
        .name(format!("reef-push-{}", job.request.repo))
        .spawn(move || {
            let outcome = run_on_runtime(&job, &stop, span);
            drop(turn);
            // The caller may have stopped waiting.
            let _ = done.send(outcome);
        })
        .map_err(StorePushError::Thread)?;
    let landed = tokio::select! {
        biased;
        outcome = outcome => outcome.unwrap_or(Err(StorePushError::Panicked)),
        () = shutdown.cancelled() => progress.stopping().map(|pushed| (pushed, None)),
    };
    let (mut answer, ticket) = landed?;
    if let Some(ticket) = ticket {
        // Why the push could not save what it owes says more than what the sender met.
        let unsaved = answer.attestations.problem.take();
        answer.attestations = ticket.wait().await;
        answer.attestations.problem = unsaved.or(answer.attestations.problem);
    }
    Ok(answer)
}

/// The answer of a push's thread, and its wait for the sender.
type Landed = (StorePushed, Option<Ticket>);

fn run_on_runtime(
    job: &Job,
    shutdown: &CancellationToken,
    span: tracing::Span,
) -> Result<Landed, StorePushError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(StorePushError::Thread)?;
    runtime.block_on(
        async {
            tokio::select! {
                biased;
                () = shutdown.cancelled() => job.progress.stopping().map(|pushed| (pushed, None)),
                outcome = job.run() => outcome,
            }
        }
        .instrument(span),
    )
}

/// What one push's thread holds.
struct Job {
    db: Arc<Db>,
    handle: RepoHandle,
    create_lock: Arc<tokio::sync::RwLock<()>>,
    sigstore: Option<Arc<TrustedRoot>>,
    senders: Arc<Senders>,
    shutdown: CancellationToken,
    progress: Arc<Progress>,
    #[cfg(feature = "testing")]
    hook: Option<Hook>,
    /// How long the sender gives one call to the store.
    budget: Duration,
    /// How long the push waits for the sender.
    push_wait: Duration,
    key: RefKey,
    request: StorePush,
}

impl Job {
    async fn run(&self) -> Result<Landed, StorePushError> {
        let StorePush {
            repo,
            ref remote,
            ref credential,
            ref agent,
            ..
        } = self.request;
        let row = self
            .db
            .store_remote(repo, remote)?
            .ok_or_else(|| StorePushError::NoRemote(remote.clone()))?;
        if let Some(why) = row.stopped {
            return Err(StorePushError::Stopped {
                remote: remote.clone(),
                why,
            });
        }
        let Some(endpoint) = &row.endpoint else {
            tracing::error!(
                store_remote = %remote,
                "the URL and pin the store remote was made for are missing or damaged"
            );
            return Err(StorePushError::NoEndpoint(remote.clone()));
        };
        if *endpoint != credential.remote {
            return Err(StorePushError::OtherEndpoint(remote.clone()));
        }
        let (plan, cache) = self.plan(None).await?;
        let before = Timestamp(Timestamp::now().0.saturating_sub(STAGING_ID_MILLIS));
        self.db
            .drop_staging_ids_before(repo, remote, &self.key, before)?;
        // Read before the first request: after a clear from here on, what the store answers
        // may be too old to mark from.
        let since = cache.clear_count().map_err(StorePushError::Cache)?;
        let host = Host {
            db: Arc::clone(&self.db),
            repo,
            remote: remote.clone(),
            key: self.key.clone(),
            cache: Arc::clone(&cache),
            since: Mutex::new(since),
        };
        let (pushed, found) = self
            .send(&row.store_repository_id, &cache, &host, &plan)
            .await?;
        self.reached(PushPoint::Answered)?;
        // Whatever fails now, the store has the push.
        // Owed before the view records the push: a push cut between them finds the same
        // commits again. Failing, it saves no tip, and a later push that reaches them does.
        self.owe(&row, found, plan.new).await;
        let recorded = self
            .record(&plan)
            .await
            .map_err(|error| StorePushError::Unrecorded(Box::new(error)))?;
        if let Err(error) = self.db.forget_sent_commits(repo, remote, &self.key) {
            tracing::warn!(error = %ErrorChain(&error), "cannot forget the commits sent");
        }
        *lock(&self.progress.landed) = Some((plan.new, recorded));
        self.reached(PushPoint::Recorded)?;
        self.mark(&cache, &pushed, *lock(&host.since));
        self.reached(PushPoint::Marked)?;
        tracing::info!(
            store_remote = %remote,
            r#ref = %self.key.label(),
            commit = %plan.new.hex(),
            agent = %agent,
            "pushed to a store"
        );
        // Asked for here, so that a push its caller gave up on still sends.
        let ticket = self.senders.request(Context {
            db: Arc::clone(&self.db),
            repo,
            remote: remote.clone(),
            handle: self.handle.clone(),
            sigstore: self.sigstore.clone(),
            credential: credential.clone(),
            shutdown: self.shutdown.clone(),
            budget: self.budget,
            push_wait: self.push_wait,
            #[cfg(feature = "testing")]
            hook: self.hook.clone(),
        });
        let pushed = self.progress.pushed().ok_or(StorePushError::Stopping)?;
        Ok((pushed, Some(ticket)))
    }

    /// Saves what the push owes the remote. The push has succeeded, so a failure is only
    /// reported, as is how much is owed for a shutdown to answer with.
    async fn owe(&self, row: &StoreRemoteRow, found: Option<ObjectId>, new: ObjectId) {
        let (repo, remote) = (self.request.repo, &self.request.remote);
        let step = attest::Step {
            db: &self.db,
            repo,
            remote,
            row,
            handle: &self.handle,
            health: &Mutex::default(),
            budget: self.budget,
            sigstore: self.sigstore.clone(),
            report: &|_| {},
        };
        // What the store was found to have first: an amend since leaves it outside `new`.
        let owed = async {
            if let Some(found) = found {
                step.owe(found).await?;
            }
            step.owe(new).await
        };
        let problem = owed.await.err().map(|error| {
            tracing::warn!(
                store_remote = %remote,
                error = %ErrorChain(&error),
                "cannot save what the push owes; a later push finds it again"
            );
            ErrorChain(&error).to_string()
        });
        let owed = self.db.count_owed_attestations(repo, remote);
        let mut report = lock(&self.progress.attestations);
        report.owed = owed.unwrap_or_default();
        report.problem = problem;
    }

    /// What to push, read from the repository as it is now, and the cache to read it from.
    /// `sent` is a commit the store has under the ref, to move it from in place of where the
    /// view or the caller last saw it.
    async fn plan(
        &self,
        sent: Option<ObjectId>,
    ) -> Result<(BookmarkPush, Arc<ObjectCache>), StorePushError> {
        let remote = self.request.remote.clone();
        let target = self.request.target.clone();
        self.handle
            .call_async(move |head| {
                async move {
                    let repo = head.refresh().await.map_err(StorePushError::Load)?;
                    let cache = head.repo.reef_cache().ok_or(StorePushError::NotReef)?;
                    let plan = match target {
                        StorePushTarget::Bookmark { name, force } => {
                            plan_bookmark_push(&repo, &remote, &name, force, sent)
                                .await
                                .map_err(StorePushError::Bookmark)?
                        }
                        StorePushTarget::Change {
                            commit,
                            expected,
                            force,
                        } => BookmarkPush {
                            new: commit,
                            expected: sent.or(expected),
                            rewrites: force,
                        },
                    };
                    Ok((plan, cache))
                }
                .boxed_local()
            })
            .await?
    }

    /// Sends `plan` and moves the ref.
    ///
    /// A push whose answer was lost, or that ended before it was recorded, leaves the ref at a
    /// commit the view does not name, and the next one is refused as moved. So the commit is
    /// saved before it is sent, and a refused push is sent once more from the saved commit the
    /// ref is at. The store still compares and sets: a ref another writer moved is at no
    /// commit sent from here.
    async fn send(
        &self,
        store_repository_id: &str,
        cache: &ObjectCache,
        host: &Host,
        plan: &BookmarkPush,
    ) -> Result<(Pushed, Option<ObjectId>), StorePushError> {
        let repo = self.request.repo;
        let remote = &self.request.remote;
        let repository = self
            .connect(store_repository_id)
            .await
            .map_err(|error| self.failed(cache, error.into()))?;
        let from = plan.expected;
        let sent = self.db.sent_commits(repo, remote, &self.key, from)?;
        self.db
            .save_sent_commit(repo, remote, &self.key, from, plan.new)?;
        let update = |plan: &BookmarkPush| Push {
            key: self.key.clone(),
            expected: plan.expected,
            new: plan.new,
            force: plan.rewrites,
            description: format!("push {}", self.key.label()),
            agent: self.request.agent.clone(),
        };
        let mut outcome = repository.push(cache, host, &update(plan)).await;
        // A commit an earlier push sent, which the store shows it has.
        let mut found = None;
        if !sent.is_empty()
            && matches!(
                outcome,
                Err(reef_sync::PushError::Store(SyncError::RefMoved { .. }))
            )
        {
            let at = self
                .ref_on_store(&repository)
                .await
                .map_err(|error| self.failed(cache, error.into()))?;
            if let Some(at) = at.filter(|at| sent.contains(at)) {
                // Saved again, as the newest: the limit must not drop what the store has.
                self.db
                    .save_sent_commit(repo, remote, &self.key, from, at)?;
                let (again, _) = self.plan(Some(at)).await?;
                // The local bookmark may have moved since `plan`.
                if again.new == plan.new {
                    outcome = repository.push(cache, host, &update(&again)).await;
                    found = Some(at);
                }
            }
        }
        let pushed = outcome.map_err(|error| self.failed(cache, error))?;
        Ok((pushed, found))
    }

    async fn connect(&self, store_repository_id: &str) -> Result<Repository, SyncError> {
        let credential = &self.request.credential;
        let positions = Arc::new(Positions {
            db: Arc::clone(&self.db),
            repo: self.request.repo,
            remote: self.request.remote.clone(),
        });
        Store::connect(&credential.remote, credential)
            .await?
            .repository(store_repository_id, positions)
            .await
    }

    /// The commit the pushed ref names on the store.
    async fn ref_on_store(&self, repository: &Repository) -> Result<Option<ObjectId>, SyncError> {
        let (bookmarks, changes) = match &self.key {
            RefKey::Bookmark(name) => (vec![name.clone()], Vec::new()),
            RefKey::ChangeId(change) => (Vec::new(), vec![change.clone()]),
        };
        let listed = repository.list_refs(&bookmarks, &changes).await?;
        Ok(listed
            .refs
            .into_iter()
            .find(|found| found.key == self.key)
            .map(|found| found.commit))
    }

    /// The error of a failed push. When the failure says the store no longer vouches for what
    /// it held, every mark is cleared first, and then the remote is stopped if the store went
    /// back: a crash between the two leaves a remote that the next answer stops again.
    fn failed(&self, cache: &ObjectCache, source: reef_sync::PushError) -> StorePushError {
        let remote = self.request.remote.clone();
        let doubt = match &source {
            reef_sync::PushError::Store(error) => doubt(error),
            _ => None,
        };
        let Some(doubt) = doubt else {
            return StorePushError::Push { remote, source };
        };
        tracing::warn!(
            store_remote = %remote,
            error = %ErrorChain(&source),
            "the store no longer vouches for what it held; clearing every store mark"
        );
        // What it was given is no longer known: everything it is owed is worked out again.
        if let Err(error) = self.db.forget_attestations(self.request.repo, &remote) {
            tracing::warn!(error = %ErrorChain(&error), "cannot forget what was owed");
        }
        if let Err(error) = cache.clear_on_store() {
            return StorePushError::Marks {
                store: Box::new(source),
                source: error,
            };
        }
        let Doubt::Stop(why) = doubt else {
            return StorePushError::Push { remote, source };
        };
        if let Err(crash) = self.reached(PushPoint::Cleared) {
            return crash;
        }
        match self.db.stop_store_remote(self.request.repo, &remote, why) {
            Ok(()) => StorePushError::NowStopped {
                remote,
                why,
                source,
            },
            Err(error) => error.into(),
        }
    }

    /// Records the remote bookmark at what was pushed. A change ref has no place in the view.
    async fn record(&self, plan: &BookmarkPush) -> Result<Option<OperationIdHex>, StorePushError> {
        let StorePushTarget::Bookmark { ref name, .. } = self.request.target else {
            return Ok(None);
        };
        let name = name.clone();
        let remote = self.request.remote.clone();
        let mut meta = OpMeta::new(OpKind::Publish, store_push_description(&name, &remote));
        meta.agent = Some(self.request.agent.clone());
        let (from, to) = (plan.expected, plan.new);
        let _shared = self.create_lock.read().await;
        self.handle
            .call_async(move |head| {
                async move {
                    head.refresh().await.map_err(StorePushError::Load)?;
                    head.repo
                        .record_remote_bookmark(&remote, &name, from, to, &meta)
                        .await
                        .map_err(StorePushError::Bookmark)
                }
                .boxed_local()
            })
            .await?
    }

    /// Marks what the push reached, if the answer is still from the store's epoch and no one
    /// cleared the marks since `since`. A failure only leaves objects unmarked, which costs a
    /// later push the asking.
    fn mark(&self, cache: &ObjectCache, pushed: &Pushed, since: ClearCount) {
        let row = self
            .db
            .store_remote(self.request.repo, &self.request.remote);
        match row {
            Ok(Some(row)) if row.stopped.is_none() && row.position.epoch == pushed.epoch => {
                if self.reached(PushPoint::Checked).is_err() {
                    return;
                }
                match cache.mark_on_store(&pushed.reached, since) {
                    Ok(true) => {}
                    Ok(false) => tracing::info!("nothing marked: the marks were cleared meanwhile"),
                    Err(error) => {
                        tracing::warn!(error = %ErrorChain(&error), "cannot mark what was pushed");
                    }
                }
            }
            Ok(_) => tracing::info!("nothing marked: the remote changed since the store answered"),
            Err(error) => {
                tracing::warn!(error = %ErrorChain(&error), "cannot mark what was pushed");
            }
        }
    }

    #[cfg(feature = "testing")]
    fn reached(&self, point: PushPoint) -> Result<(), StorePushError> {
        match &self.hook {
            Some(hook) if hook(point) => Err(StorePushError::Stopping),
            _ => Ok(()),
        }
    }

    #[cfg(not(feature = "testing"))]
    #[allow(
        clippy::unused_self,
        clippy::unnecessary_wraps,
        reason = "the signature the testing build has"
    )]
    fn reached(&self, _point: PushPoint) -> Result<(), StorePushError> {
        Ok(())
    }
}

/// What a failed call says of what the store holds.
enum Doubt {
    /// The repository is not there for this token. It may be a permission or a typing error,
    /// so the remote is not stopped: a stop needs a person.
    Gone,
    /// The store went back, or is not the one it was.
    Stop(StoreStop),
}

fn doubt(error: &SyncError) -> Option<Doubt> {
    match error {
        SyncError::StoreRestored { .. } => Some(Doubt::Stop(StoreStop::Restored)),
        SyncError::StoreRolledBack { .. } => Some(Doubt::Stop(StoreStop::RolledBack)),
        SyncError::WrongRepository { .. } => Some(Doubt::Stop(StoreStop::WrongRepository)),
        SyncError::Refused(refusal) if refusal.reason == reef_api::error::REPOSITORY_NOT_FOUND => {
            Some(Doubt::Gone)
        }
        SyncError::OutcomeUnknown { cause } => doubt(cause),
        _ => None,
    }
}

/// The saved position of one remote, in `store_remotes`.
pub(super) struct Positions {
    pub(super) db: Arc<Db>,
    pub(super) repo: RepoId,
    pub(super) remote: String,
}

impl PositionBook for Positions {
    fn saved(&self) -> Result<Option<Position>, BoxError> {
        let row = self
            .db
            .store_remote(self.repo, &self.remote)?
            .ok_or("the store remote was removed")?;
        if let Some(why) = row.stopped {
            return Err(format!("pushes to the store remote are stopped, since {why}").into());
        }
        Ok(Some(row.position))
    }

    fn advance(&self, position: Position) -> Result<(), BoxError> {
        if self
            .db
            .advance_store_position(self.repo, &self.remote, position)?
        {
            return Ok(());
        }
        Err("the store remote was stopped, reset or removed during the push".into())
    }
}

/// The daemon's part of one `reef-sync` push.
struct Host {
    db: Arc<Db>,
    repo: RepoId,
    remote: String,
    key: RefKey,
    cache: Arc<ObjectCache>,
    /// The count of clears the push's marks are made against: its own clear raises it.
    since: Mutex<ClearCount>,
}

impl PushHost for Host {
    fn staging_ids(&self) -> Result<Vec<PushId>, BoxError> {
        Ok(self.db.staging_ids(self.repo, &self.remote, &self.key)?)
    }

    fn save_staging_id(&self, id: PushId) -> Result<(), BoxError> {
        let now = Timestamp::now();
        self.db
            .save_staging_id(self.repo, &self.remote, &self.key, id, now)?;
        Ok(())
    }

    fn staging_under(&self, id: PushId) -> Result<(), BoxError> {
        self.save_staging_id(id)
    }

    fn forget_staging_ids(&self, ids: &[PushId]) -> Result<(), BoxError> {
        Ok(self.db.forget_staging_ids(self.repo, ids)?)
    }

    fn clear_marks(&self) -> Result<(), BoxError> {
        *lock(&self.since) = self.cache.clear_on_store()?;
        Ok(())
    }
}
