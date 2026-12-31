//! Snapshots of workspaces: why one is taken ([`SnapshotKind`]) and the
//! [`Scheduler`] that takes them automatically (R1.13).
//!
//! # Scheduling
//!
//! The daemon's watchers ([`crate::watcher`]: at most one notify and one
//! Watchman watcher, each created when a workspace first needs it) report
//! debounced changes per workspace. Each tracked workspace has one scheduler entry: an event
//! marks it dirty, and a snapshot starts once `watcher.min_interval` has
//! passed since its last one finished. Events during a snapshot mark it
//! dirty again, so exactly one more follows. A workspace never has more than
//! one snapshot in flight, and the queue behind it is never deeper than one.
//!
//! A workspace with no event since its last snapshot is snapshotted anyway
//! once that has lasted `watcher.fallback_interval` (60 s) if its journal
//! is stale ([`journal`]: its watch is not up, its last snapshot failed, it
//! was tracked again after a time unwatched, events were lost), and
//! `watcher.watched_fallback_interval` (10 minutes) since its last full
//! scan otherwise. A busy notify workspace gets a full scan on the same
//! timer: its next scheduled snapshot once its last full scan is older than
//! `watched_fallback_interval` is full (R2.23). That bounds how long a
//! change no event names (a write through a hard link from outside the
//! root) can hide from a read, and is where such misses are found. At 60 s
//! for every workspace, the full scans of 200 idle 100,000-file workspaces
//! outran the scan pool (R1.23, `docs/load-tests.md`).
//!
//! A failed notify watch is retried on the fallback timer with backoff, first
//! after `watcher.fallback_interval` and doubling up to
//! `watcher.watched_fallback_interval.max(watcher.fallback_interval)`, one
//! retry at a time daemon-wide, with at least as much idle time after each
//! retry as it took, for as long as the workspace is tracked. A watcher that
//! failed to start is retried too, but cannot succeed until a daemon restart.
//! Watchman keeps its own reconnect.
//!
//! Explicit snapshots ([`Scheduler::snapshot_now`], the `Snapshot` RPC,
//! release) wait for one in flight and then run, so they always see the
//! files as they are when they start. A read's snapshot
//! (`Manager::snapshot_for_read`) is narrowed to the journal once it has
//! synced with the watcher (R2.23).
//!
//! # Narrowed scans
//!
//! Each workspace's [`journal`] keeps the paths reported since its last
//! scan, relative to its canonical root (R1.30, ADR 0026, R2.23), fed on
//! notify's own thread before the debouncer. A watcher snapshot of a notify
//! workspace scans only those paths and everything under them, not every
//! tracked file. Every snapshot takes the journal once it holds its scan
//! permit, so events that arrive while it waits for one join it, and events
//! during the scan go to the next. A stale journal (an overflow, more than
//! `watcher.narrowed_max_paths` paths, `.reefignore` or the root among
//! them) means a full scan. Full scans also remain for explicit snapshots,
//! fallback and timer snapshots, Watchman workspaces (jj narrows those
//! itself, R1.14), and a working copy that is stale or has no working-copy
//! commit in the view (`Repo::begin_snapshot`). A watcher snapshot that
//! takes an empty, fresh journal skips its scan: a read's covered it.
//!
//! # Concurrency
//!
//! Scans run on tokio's blocking pool, at most `watcher.max_concurrent_scans`
//! at once; the repository thread runs only each snapshot's transaction
//! (R1.03, ADR 0012). The pipeline itself is
//! [`Manager`]'s, in `workspace/snapshot.rs`.
//!
//! jj-lib walks the working copy on rayon's current thread pool. Each scan
//! slot has its own pool: on the global pool, a worker waiting for one
//! scan's directory jobs steals jobs of other scans, so every scan in the
//! daemon finishes only when the slowest one it touched does (a workspace
//! hashing ten thousand new files would hold up all the others).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock, Weak};
use std::time::{Duration, Instant};

use reef_lib::error::ErrorChain;
use reef_lib::jj::snapshot::UntrackedReasonKind;
use reef_lib::jj::{CommitIdHex, OperationIdHex};
use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::config::{WatcherBackend, WatcherSection};
use crate::model::{WatcherKind, WorkspaceId};
use crate::watcher::{
    Attach, AttachGate, CreateClock, HealthHook, NoWatcher, PendingWatch, WatchError, WatchEvent,
    Watcher, new_watcher, skip_prefixes,
};
use crate::workspace::{Manager, ManagerError};

pub mod index;
pub mod journal;

pub use journal::{Journals, WalkReason};

/// Events waiting for the scheduler; more are dropped (and counted) by the
/// watcher, and the fallback timer covers their workspaces.
const EVENT_QUEUE: usize = 4096;

/// How often the summary line is logged.
const SUMMARY_INTERVAL: Duration = Duration::from_mins(1);

/// The longest the scheduler waits between checks for due snapshots.
const MAX_TICK: Duration = Duration::from_millis(100);

/// The longest delay a retry falls back to when `now + delay` overflows.
const MAX_RETRY_DELAY: Duration = Duration::from_hours(24);

/// Why a snapshot was taken, as R1.16's `snapshots.kind` records it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotKind {
    /// The filesystem watcher saw changes, or the fallback timer fired.
    Watcher,
    /// A client asked: the `Snapshot` RPC, or `Inspect` with
    /// `snapshot_first`.
    Explicit,
    /// Before a release or reclaim.
    Final,
    /// Before a workspace moves to another change (R1.06).
    Move,
    /// While the daemon shuts down.
    Shutdown,
}

impl SnapshotKind {
    /// Every kind, in declaration order.
    pub const ALL: &[SnapshotKind] = &[
        Self::Watcher,
        Self::Explicit,
        Self::Final,
        Self::Move,
        Self::Shutdown,
    ];

    /// The stored name: `watcher`, `explicit`, `final`, `move`, `shutdown`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Watcher => "watcher",
            Self::Explicit => "explicit",
            Self::Final => "final",
            Self::Move => "move",
            Self::Shutdown => "shutdown",
        }
    }
}

/// Text that is not a [`SnapshotKind`]'s stored name.
#[derive(Debug, thiserror::Error)]
#[error("unknown snapshot kind {0:?}")]
pub struct UnknownSnapshotKind(pub String);

impl FromStr for SnapshotKind {
    type Err = UnknownSnapshotKind;

    /// Parses a stored name, as [`SnapshotKind::as_str`] writes it.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .copied()
            .find(|kind| kind.as_str() == text)
            .ok_or_else(|| UnknownSnapshotKind(text.to_owned()))
    }
}

impl ToSql for SnapshotKind {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::from(self.as_str()))
    }
}

impl FromSql for SnapshotKind {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        value
            .as_str()?
            .parse()
            .map_err(|error| FromSqlError::Other(Box::new(error)))
    }
}

/// The operation description for a snapshot of `kind` (README, "Operation
/// descriptions"). `reason` is the parenthesized reason of a final snapshot
/// (default `released`) and the target change of a move.
pub fn description(kind: SnapshotKind, id: WorkspaceId, reason: Option<&str>) -> String {
    match (kind, reason) {
        (SnapshotKind::Final, reason) => format!(
            "reef: final snapshot of workspace {id} ({})",
            reason.unwrap_or("released")
        ),
        (SnapshotKind::Shutdown, _) => format!("reef: final snapshot of workspace {id} (shutdown)"),
        (SnapshotKind::Move, Some(change)) => format!("reef: move workspace {id} to {change}"),
        (SnapshotKind::Watcher | SnapshotKind::Explicit | SnapshotKind::Move, _) => {
            format!("reef: snapshot workspace {id}")
        }
    }
}

/// What one snapshot did.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent facts R1.16 and R1.20 read, not states of one machine"
)]
pub struct SnapshotOutcome {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// Why it ran.
    pub kind: SnapshotKind,
    /// Whether an operation was written.
    pub changed: bool,
    /// The working copy was stale with no edits of its own and was updated
    /// to its rewritten commit; no operation was written.
    pub adopted: bool,
    /// The snapshot rewrote a commit that was no longer the workspace's
    /// working-copy commit. The change is marked divergent, though it can
    /// have only one visible commit (ADR 0089).
    pub divergent: bool,
    /// The view had no working-copy commit for the workspace, so it was
    /// given a new change.
    pub recovered: bool,
    /// The working-copy commit had landed (on `trunk()` or under a tag), so
    /// the edits went into a new change on it rather than amending it
    /// (issue #248): the landed commit.
    pub started_on: Option<CommitIdHex>,
    /// The new operation when `changed`, else the head the scan ran at.
    pub op_id: OperationIdHex,
    /// The workspace's working-copy commit afterwards.
    pub commit_id: CommitIdHex,
    /// Its change, in hex.
    pub change_id: String,
    /// The commit an operation rewrote, when `changed` and the change was
    /// not recovered (R2.10).
    pub rewrote: Option<CommitIdHex>,
    /// The workspace's edits were carried onto the commit a write moved it
    /// to, rather than diverging (issue #80, ADR 0039): `rewrote` is the
    /// write's commit.
    pub carried: bool,
    /// From the first event that triggered it (or from the request) to the
    /// working-copy state being saved.
    pub latency_ms: u64,
    /// Distinct paths the watcher reported since the previous snapshot, as
    /// of its scan; 0 when they became *everything* (see the module docs).
    pub paths_count: usize,
    /// The scan covered only the reported paths, and everything under them
    /// (R1.30).
    pub narrowed: bool,
    /// How long jj's scan of the working copy took, in milliseconds: the
    /// reported paths for a narrowed scan or a Watchman workspace (R1.14),
    /// all tracked files otherwise.
    pub scan_ms: u64,
    /// The part of `scan_ms` spent locking the working copy, which reloads
    /// jj's tree state from disk (R1.30).
    pub load_ms: u64,
    /// The part of `scan_ms` spent walking the files (R1.30).
    pub walk_ms: u64,
    /// Why it walked every tracked file of a notify workspace rather than
    /// the journal's paths, or why a Watchman workspace's journal was stale
    /// (R2.23); `None` when the index answered it.
    pub walk_reason: Option<WalkReason>,
}

/// Why [`Scheduler::track`] is watching a workspace (R1.29). Only a create
/// lets the watcher defer the watch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackReason {
    /// The workspace was just created.
    Created,
    /// The daemon started and loaded it.
    Loaded,
    /// A release or reclaim was aborted and it is active again.
    Restored,
    /// Its skip list or mount changed: a move (R1.06), or a test setting
    /// its spec.
    Rewatched,
    /// A failed notify watch is being retried on the fallback timer with
    /// backoff; it attaches inline on both platforms. A watcher that failed
    /// to start is cached as a dummy that always fails, so its retries only
    /// succeed after a daemon restart.
    Retried,
}

/// A post-snapshot hook; see [`Scheduler::on_snapshot`].
pub type SnapshotHook = Box<dyn Fn(&SnapshotOutcome) + Send + Sync>;

/// Schedules every workspace's snapshots; one per daemon, owned by the
/// [`Manager`].
pub struct Scheduler {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Scheduler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Scheduler")
            .field("tracked", &self.inner.lock_entries().len())
            .finish_non_exhaustive()
    }
}

struct Inner {
    config: WatcherSection,
    /// Idle scan pools, one per permit in use at most.
    pools: Mutex<Vec<Arc<rayon::ThreadPool>>>,
    /// Threads in each scan pool.
    pool_threads: usize,
    manager: Weak<Manager>,
    /// The watchers, by kind, created on first use.
    watchers: Mutex<HashMap<WatcherKind, Arc<dyn Watcher>>>,
    /// What every watcher sends to.
    events_tx: mpsc::Sender<WatchEvent>,
    events: Mutex<Option<mpsc::Receiver<WatchEvent>>>,
    /// Given to every watcher: a watch set up in the background comes up
    /// or fails through it.
    health: HealthHook,
    /// When the latest create started; the Watchman watcher defers by it.
    creates: Arc<CreateClock>,
    /// Holds notify's background attaches (a test hook).
    attaches: Arc<AttachGate>,
    entries: Mutex<HashMap<WorkspaceId, Entry>>,
    /// Every workspace's journal (R2.23).
    journals: Arc<Journals>,
    scans: Arc<Semaphore>,
    hooks: RwLock<Vec<SnapshotHook>>,
    tasks: Mutex<JoinSet<()>>,
    stats: Mutex<Stats>,
    stop: CancellationToken,
    /// Open [`AllPauseGuard`]s: while any is, no automatic snapshot of any
    /// workspace starts (a quiesce, R1.18).
    paused_all: AtomicUsize,
    /// Test hook: drop every event, as if the watcher had lost them.
    drop_events: AtomicBool,
    /// Test hook: fail every watch, as if no watcher could start.
    refuse_watches: AtomicBool,
    /// A notify watch retry is in flight daemon-wide. One at a time keeps a
    /// stalled macOS attach from holding the debouncer's lock for several
    /// workspaces at once.
    rewatching: AtomicBool,
    /// When the last retry ended and how long it took: `start_due` waits at
    /// least that long before the next retry, so retries hold the
    /// debouncer's lock at most half the time.
    last_retry: Mutex<Option<(Instant, Duration)>>,
    /// Test hook: while [`Scheduler::hold_events`]' guard holds it for
    /// writing, the scheduler waits before it handles a watcher's event.
    #[cfg(any(test, feature = "testing"))]
    event_hold: Arc<tokio::sync::RwLock<()>>,
    /// Test hook: events at that hold, or being handled after it.
    #[cfg(any(test, feature = "testing"))]
    held_events: AtomicUsize,
    /// Test hook: while [`Scheduler::hold_scans`]' guard holds it for
    /// writing, every snapshot waits after taking its trigger.
    #[cfg(any(test, feature = "testing"))]
    scan_hold: Arc<tokio::sync::RwLock<()>>,
    /// Test hook: snapshots waiting at the hold now.
    #[cfg(any(test, feature = "testing"))]
    held: AtomicUsize,
    /// Test hook: while [`Scheduler::hold_follows`]' guard holds it for
    /// writing, every write waits between its write and its follow-ups.
    #[cfg(any(test, feature = "testing"))]
    follow_hold: Arc<tokio::sync::RwLock<()>>,
    /// Test hook: writes waiting at the follow hold now.
    #[cfg(any(test, feature = "testing"))]
    held_follows: AtomicUsize,
    #[cfg(any(test, feature = "testing"))]
    write_hold: Arc<tokio::sync::RwLock<()>>,
    #[cfg(any(test, feature = "testing"))]
    held_writes: AtomicUsize,
    /// Test hook: while [`Scheduler::hold_reads`]' guard holds it for
    /// writing, every request waits after the snapshot it takes first.
    #[cfg(any(test, feature = "testing"))]
    read_hold: Arc<tokio::sync::RwLock<()>>,
    /// Test hook: requests waiting at the read hold now.
    #[cfg(any(test, feature = "testing"))]
    held_reads: AtomicUsize,
    /// Test hook: while [`Scheduler::hold_commits`]' guard holds the lock
    /// for writing, the workspace's snapshots wait after their scan.
    #[cfg(any(test, feature = "testing"))]
    commit_hold: Mutex<Option<(WorkspaceId, Arc<tokio::sync::RwLock<()>>)>>,
    /// Test hook: snapshots waiting at the commit hold now.
    #[cfg(any(test, feature = "testing"))]
    held_commits: AtomicUsize,
    /// Test hook: while [`Scheduler::hold_records`]' guard holds the lock
    /// for writing, the workspace's snapshots wait after their commit and
    /// before they record the commit's row.
    #[cfg(any(test, feature = "testing"))]
    record_hold: Mutex<Option<(WorkspaceId, Arc<tokio::sync::RwLock<()>>)>>,
    /// Test hook: snapshots waiting at the record hold now.
    #[cfg(any(test, feature = "testing"))]
    held_records: AtomicUsize,
    /// Test hook: every snapshot fails before it scans.
    #[cfg(any(test, feature = "testing"))]
    fail_scans: AtomicBool,
    /// Test hook: every carried snapshot's check-out fails.
    #[cfg(any(test, feature = "testing"))]
    fail_check_outs: AtomicBool,
    /// Test hook: every snapshot fails to save its working-copy state.
    #[cfg(any(test, feature = "testing"))]
    fail_finishes: AtomicBool,
}

/// One tracked workspace. Its changed paths and whether they can be
/// trusted are its journal's ([`Journals`]).
#[derive(Debug)]
struct Entry {
    /// Which watcher watches it.
    watcher: WatcherKind,
    /// When the first event since the last snapshot began arrived.
    dirty_since: Option<Instant>,
    /// A watcher or fallback snapshot has been started and has not ended.
    task: bool,
    /// When the last snapshot ended (or tracking began).
    last_completed: Instant,
    /// When the last successful full scan ended (or tracking began): a
    /// notify workspace is fully scanned `watched_fallback_interval` after
    /// it, busy or idle (R2.23).
    last_full_completed: Instant,
    /// Open [`PauseGuard`]s.
    paused: usize,
    /// Untracked paths already warned about.
    untracked_reported: HashSet<String>,
    /// A notify watch that is down, and when its next retry is due.
    retry: Option<Retry>,
    /// Bumped on every track; a retry whose value changed no longer owns
    /// the watch's outcome.
    generation: u64,
}

/// A failed notify watch waiting for its next retry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Retry {
    /// The next retry's attempt index; the first retry is 0.
    attempt: u32,
    /// When the next retry may start.
    due: Instant,
}

impl Entry {
    /// Schedules or pushes back this entry's retry after its notify watch
    /// failed. Watchman retries its own subscriptions.
    fn watch_down(&mut self, config: &WatcherSection, now: Instant) {
        if self.watcher != WatcherKind::Notify {
            return;
        }
        // `start_due` bumps the attempt when it starts a retry, so a failure
        // waits that attempt's delay.
        let attempt = self.retry.map_or(0, |retry| retry.attempt);
        self.retry = Some(Retry {
            attempt,
            due: retry_due(config, attempt, now),
        });
    }
}

/// When the retry at `attempt` is due after a failure at `now`. An absurd
/// configured interval falls back to the cap clamped to a day instead of
/// overflowing `Instant`.
fn retry_due(config: &WatcherSection, attempt: u32, now: Instant) -> Instant {
    let cap = config
        .watched_fallback_interval
        .max(config.fallback_interval);
    let delay = config
        .fallback_interval
        .saturating_mul(2u32.saturating_pow(attempt))
        .min(cap);
    now.checked_add(delay)
        .unwrap_or_else(|| now.checked_add(cap.min(MAX_RETRY_DELAY)).unwrap_or(now))
}

/// Starts the earliest due retry among `entries`, pushing only its due time
/// forward so a retry that ends without an outcome is not picked again every
/// tick and no other due workspace is starved.
fn pick_retry(
    entries: &mut HashMap<WorkspaceId, Entry>,
    config: &WatcherSection,
    now: Instant,
) -> Option<WorkspaceId> {
    let ws = entries
        .iter()
        .filter(|(_, entry)| entry.paused == 0 && entry.retry.is_some_and(|retry| retry.due <= now))
        .min_by_key(|(_, entry)| entry.retry.map(|retry| retry.due))
        .map(|(ws, _)| *ws)?;
    let entry = entries.get_mut(&ws)?;
    let attempt = entry.retry?.attempt.saturating_add(1);
    entry.retry = Some(Retry {
        attempt,
        due: retry_due(config, attempt, now),
    });
    Some(ws)
}

#[derive(Debug, Default)]
struct Stats {
    /// Scans holding a permit now, and the most ever.
    running: usize,
    running_max: usize,
    /// Scans waiting for a permit now.
    waiting: usize,
    /// This summary window: completed scans, the longest queue, the longest
    /// wait.
    window_scans: u64,
    window_queued_max: usize,
    window_wait_max: Duration,
}

/// How a watcher or fallback snapshot ended; see
/// `Manager::scheduled_snapshot`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scheduled {
    /// None ran: the workspace is paused or no longer active, or an explicit
    /// snapshot covered its events meanwhile.
    Skipped,
    /// It ran.
    Taken,
    /// It ran and failed, or could not run (the workspace is not loaded).
    Failed,
}

/// What a snapshot run takes from its scheduler entry: when it starts
/// ([`Scheduler::take_trigger`]), and once it holds a scan permit
/// ([`Scheduler::take_reported`]).
#[derive(Clone, Debug, Default)]
pub(crate) struct Trigger {
    /// The first event since the previous snapshot, if any.
    pub(crate) first_event: Option<Instant>,
    /// Started by events, or by a read that synced, not by a timer or a
    /// request for a snapshot: the scan may be narrowed.
    pub(crate) from_events: bool,
    /// Paths reported since the previous scan, relative to the workspace
    /// root; empty when `stale`.
    pub(crate) paths: Vec<PathBuf>,
    /// Why the paths cannot be trusted, if they cannot ([`journal`]).
    pub(crate) stale: Option<WalkReason>,
    /// A notify workspace: Reef narrows its scans (jj narrows Watchman's).
    pub(crate) notify: bool,
    /// The latest cookie its journal had seen when taken.
    pub(crate) sync: u64,
    /// Why a read chose to walk although the journal was fresh (it could
    /// not sync).
    pub(crate) walk: Option<WalkReason>,
}

impl Trigger {
    /// The paths to narrow the scan to, if it may be (see the module docs).
    pub(crate) fn prefixes(&self) -> Option<&[PathBuf]> {
        (self.from_events && self.notify && self.stale.is_none()).then_some(self.paths.as_slice())
    }

    /// Distinct paths reported; 0 for *everything*.
    pub(crate) fn paths_count(&self) -> usize {
        self.paths.len()
    }
}

impl Scheduler {
    /// A scheduler for `manager`. The notify watcher starts here unless
    /// `watcher.backend = "watchman"`; the Watchman watcher (and notify,
    /// then) when a workspace first needs it. A watcher that cannot start
    /// is replaced by none: its workspaces live on the fallback timer.
    /// Nothing is snapshotted automatically until [`Scheduler::start`].
    pub(crate) fn new(config: &WatcherSection, max_scans: usize, manager: Weak<Manager>) -> Self {
        let (tx, rx) = mpsc::channel(EVENT_QUEUE);
        let max_scans = max_scans.max(1);
        let cpus = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        let scheduler = Self {
            inner: Arc::new_cyclic(|weak| Inner {
                config: config.clone(),
                pools: Mutex::new(Vec::new()),
                // Every pool can use every CPU, so a lone scan walks as fast
                // as on the global pool; idle pool threads only sleep. At
                // least two, so `install` leaves a worker for jj's scope.
                pool_threads: cpus.max(2),
                manager,
                watchers: Mutex::new(HashMap::new()),
                events_tx: tx,
                events: Mutex::new(Some(rx)),
                health: health_hook(weak.clone()),
                creates: Arc::new(CreateClock::default()),
                attaches: Arc::new(AttachGate::default()),
                entries: Mutex::new(HashMap::new()),
                journals: Arc::new(Journals::new(config.narrowed_max_paths)),
                scans: Arc::new(Semaphore::new(max_scans)),
                hooks: RwLock::new(Vec::new()),
                tasks: Mutex::new(JoinSet::new()),
                stats: Mutex::new(Stats::default()),
                stop: CancellationToken::new(),
                paused_all: AtomicUsize::new(0),
                drop_events: AtomicBool::new(false),
                refuse_watches: AtomicBool::new(false),
                rewatching: AtomicBool::new(false),
                last_retry: Mutex::new(None),
                #[cfg(any(test, feature = "testing"))]
                event_hold: Arc::new(tokio::sync::RwLock::new(())),
                #[cfg(any(test, feature = "testing"))]
                held_events: AtomicUsize::new(0),
                #[cfg(any(test, feature = "testing"))]
                scan_hold: Arc::new(tokio::sync::RwLock::new(())),
                #[cfg(any(test, feature = "testing"))]
                held: AtomicUsize::new(0),
                #[cfg(any(test, feature = "testing"))]
                follow_hold: Arc::new(tokio::sync::RwLock::new(())),
                #[cfg(any(test, feature = "testing"))]
                held_follows: AtomicUsize::new(0),
                #[cfg(any(test, feature = "testing"))]
                write_hold: Arc::new(tokio::sync::RwLock::new(())),
                #[cfg(any(test, feature = "testing"))]
                held_writes: AtomicUsize::new(0),
                #[cfg(any(test, feature = "testing"))]
                read_hold: Arc::new(tokio::sync::RwLock::new(())),
                #[cfg(any(test, feature = "testing"))]
                held_reads: AtomicUsize::new(0),
                #[cfg(any(test, feature = "testing"))]
                commit_hold: Mutex::new(None),
                #[cfg(any(test, feature = "testing"))]
                held_commits: AtomicUsize::new(0),
                #[cfg(any(test, feature = "testing"))]
                record_hold: Mutex::new(None),
                #[cfg(any(test, feature = "testing"))]
                held_records: AtomicUsize::new(0),
                #[cfg(any(test, feature = "testing"))]
                fail_scans: AtomicBool::new(false),
                #[cfg(any(test, feature = "testing"))]
                fail_check_outs: AtomicBool::new(false),
                #[cfg(any(test, feature = "testing"))]
                fail_finishes: AtomicBool::new(false),
            }),
        };
        if config.backend != WatcherBackend::Watchman {
            // At start, so the daemon log shows the inotify limits.
            scheduler.inner.watcher(WatcherKind::Notify);
        }
        scheduler
    }

    /// Starts scheduling: watcher events, the fallback timer, and the
    /// per-minute summary, until `shutdown` is cancelled or
    /// [`Scheduler::stop`]. A second call does nothing.
    pub fn start(&self, shutdown: &CancellationToken) {
        let Some(events) = self
            .inner
            .events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        else {
            return;
        };
        let inner = Arc::clone(&self.inner);
        let shutdown = shutdown.clone();
        tokio::spawn(async move { inner.run(events, shutdown).await });
    }

    /// Stops scheduling and waits for watcher and fallback snapshots in
    /// flight to end. Explicit snapshots are their callers' to wait for.
    pub async fn stop(&self) {
        self.inner.stop.cancel();
        let mut tasks = std::mem::take(&mut *self.inner.lock_tasks());
        while tasks.join_next().await.is_some() {}
    }

    /// Starts watching a loaded workspace, with the watcher its row
    /// records, and scheduling its snapshots: on create, at daemon start for
    /// each active workspace, and after an aborted release. If its root
    /// cannot be watched, it is marked `attention = 'watch-failed'` and
    /// snapshotted on the fallback timer; a failed notify watch is retried
    /// on that timer with backoff, while a Watchman workspace is marked (and
    /// cleared) as its subscription goes down and comes up. Tracking a
    /// tracked workspace again re-reads its skip list.
    ///
    /// The watch is set up on the blocking pool, so whatever a watcher does
    /// to attach never holds a runtime worker (R1.29), and this returns once
    /// the workspace is watched, or its watch is pending with a full scan to
    /// follow (ADR 0028): either way a write right after is seen without
    /// waiting for the fallback timer. Only for [`TrackReason::Created`] may
    /// the watch be pending: a Watchman subscription waits for a burst of
    /// creates to end (R1.29), and on Linux a notify watch attaches on the
    /// watcher's attach thread (R1.32). The first snapshot once it is up
    /// covers whatever was written meanwhile.
    pub async fn track(&self, ws: WorkspaceId, reason: TrackReason) {
        let inner = Arc::clone(&self.inner);
        if let Err(error) = tokio::task::spawn_blocking(move || inner.track(ws, reason)).await {
            tracing::error!(workspace_id = %ws, %error, "watch task failed");
        }
    }

    /// Records that a workspace create started now (R1.29).
    pub fn create_started(&self) {
        self.inner.creates.stamp();
    }

    /// Why `ws`'s watch is not up yet, if it is pending: a Watchman
    /// subscription waiting for creates to go quiet (R1.29), or a notify
    /// watch attaching (R1.32).
    pub fn watch_pending(&self, ws: WorkspaceId) -> Option<PendingWatch> {
        let kind = self
            .inner
            .lock_entries()
            .get(&ws)
            .map(|entry| entry.watcher)?;
        let watcher = lock(&self.inner.watchers).get(&kind).cloned();
        watcher.and_then(|watcher| watcher.pending(ws))
    }

    /// Stops watching `ws` and scheduling its snapshots; events still in
    /// the queue for it are ignored. A snapshot in flight finishes.
    pub fn untrack(&self, ws: WorkspaceId) {
        let removed = self.inner.lock_entries().remove(&ws);
        let sync_dir = self.inner.journals.sync_dir(ws);
        let watchers: Vec<Arc<dyn Watcher>> = {
            let watchers = lock(&self.inner.watchers);
            match removed {
                Some(entry) => watchers.get(&entry.watcher).into_iter().cloned().collect(),
                None => watchers.values().cloned().collect(),
            }
        };
        for watcher in watchers {
            if let Err(error) = watcher.unwatch(ws) {
                tracing::warn!(workspace_id = %ws, error = %ErrorChain(&error), "cannot stop watching the workspace");
            }
        }
        self.inner.journals.untrack(ws);
        if let Some(dir) = sync_dir
            && let Err(error) = std::fs::remove_dir_all(&dir)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(workspace_id = %ws, path = %dir.display(), %error, "cannot remove the sync directory");
        }
    }

    /// Every workspace's journal (R2.23).
    pub fn journals(&self) -> &Arc<Journals> {
        &self.inner.journals
    }

    /// Snapshots `ws` now, after any snapshot in flight, and returns what
    /// it did. `reason` completes the description of a `Final` snapshot
    /// (`lease expired`; default `released`) or a `Move` (the target
    /// change). A `Final` or `Shutdown` snapshot also runs on a workspace
    /// that is `releasing`.
    pub async fn snapshot_now(
        &self,
        ws: WorkspaceId,
        kind: SnapshotKind,
        reason: Option<&str>,
    ) -> Result<SnapshotOutcome, SnapshotFailure> {
        let manager = self
            .inner
            .manager
            .upgrade()
            .ok_or(ManagerError::NotLoaded(ws))?;
        manager
            .snapshot_with(ws, kind, description(kind, ws, reason), None)
            .await
    }

    /// Holds off watcher and fallback snapshots of `ws` until the guard
    /// drops. Events still mark it dirty, and one snapshot runs after the
    /// drop if any arrived; [`Scheduler::snapshot_now`] still runs. R1.06
    /// (move) and R1.17 (GC) use it.
    pub fn pause(&self, ws: WorkspaceId) -> PauseGuard {
        let tracked = match self.inner.lock_entries().get_mut(&ws) {
            Some(entry) => {
                entry.paused += 1;
                true
            }
            None => false,
        };
        PauseGuard {
            inner: tracked.then(|| Arc::downgrade(&self.inner)),
            ws,
        }
    }

    /// Holds off watcher and fallback snapshots of every workspace until the
    /// guard drops, as [`Scheduler::pause`] does for one; events still mark
    /// workspaces dirty. A quiesce (R1.18) holds it.
    pub fn pause_all(&self) -> AllPauseGuard {
        self.inner.paused_all.fetch_add(1, Ordering::SeqCst);
        AllPauseGuard {
            inner: Arc::downgrade(&self.inner),
        }
    }

    /// Registers `hook` to run after every snapshot that ends well, after
    /// the working-copy state is saved and the row updated, in registration
    /// order, on the tokio runtime. R1.20's lockfile check runs just before
    /// them, in the pipeline itself, so it is done when the snapshot
    /// answers. The `snapshots` index row (R1.16) is not written here but before the
    /// working-copy state is saved, with the workspace's row; see
    /// `workspace/snapshot.rs`.
    pub fn on_snapshot(&self, hook: SnapshotHook) {
        self.inner
            .hooks
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .push(hook);
    }

    /// The tracked workspaces with watcher events not yet snapshotted.
    pub fn dirty(&self) -> Vec<WorkspaceId> {
        self.inner
            .lock_entries()
            .iter()
            .filter(|(_, entry)| entry.dirty_since.is_some())
            .map(|(ws, _)| *ws)
            .collect()
    }

    /// Whether `ws` is tracked.
    pub fn is_tracked(&self, ws: WorkspaceId) -> bool {
        self.inner.lock_entries().contains_key(&ws)
    }

    /// The most scans that ever ran at once.
    pub fn max_running(&self) -> usize {
        self.inner.lock_stats().running_max
    }

    /// Test hook: from now on, every watcher event is dropped, as if the
    /// watcher had lost it; only the fallback timer and explicit snapshots
    /// run.
    #[cfg(any(test, feature = "testing"))]
    pub fn pause_watcher(&self) {
        self.inner.drop_events.store(true, Ordering::Relaxed);
    }

    /// Test hook: from now on, every workspace tracked fails to be watched,
    /// as if its watcher could not start: it is marked `watch-failed` and
    /// lives on the fallback timer.
    #[cfg(any(test, feature = "testing"))]
    pub fn refuse_watches(&self) {
        self.inner.refuse_watches.store(true, Ordering::Relaxed);
    }

    /// Test hook: undoes [`Scheduler::refuse_watches`]; watches from now on
    /// attach again.
    #[cfg(any(test, feature = "testing"))]
    pub fn allow_watches(&self) {
        self.inner.refuse_watches.store(false, Ordering::Relaxed);
    }

    /// Test hook: undoes [`Scheduler::pause_watcher`]; events from now on
    /// are delivered again. Those dropped meanwhile stay lost.
    #[cfg(any(test, feature = "testing"))]
    pub fn resume_watcher(&self) {
        self.inner.drop_events.store(false, Ordering::Relaxed);
    }

    /// Test hook: delivers an event for `ws` as a watcher would, journal
    /// included, also while [`Scheduler::pause_watcher`] drops the
    /// watchers' own.
    #[cfg(any(test, feature = "testing"))]
    pub fn inject_event(&self, ws: WorkspaceId, paths: Vec<PathBuf>, everything: bool) {
        if everything {
            self.inner.journals.lost(ws);
        }
        for path in &paths {
            self.inner.journals.record(ws, path, journal::Change::Any);
        }
        self.inner.record_event(&WatchEvent {
            workspace: ws,
            paths,
            everything,
            at: Instant::now(),
        });
    }

    /// Test hook: until the guard drops, the scheduler handles no watcher
    /// event and, waiting on the first that arrives, starts no snapshot of
    /// its own either.
    #[cfg(any(test, feature = "testing"))]
    pub async fn hold_events(&self) -> EventHold {
        EventHold(Arc::clone(&self.inner.event_hold).write_owned().await)
    }

    /// Test hook: 1 while the scheduler waits at [`Scheduler::hold_events`]'
    /// hold with an event, and until it has handled that event; else 0.
    #[cfg(any(test, feature = "testing"))]
    pub fn held_events(&self) -> usize {
        self.inner.held_events.load(Ordering::SeqCst)
    }

    /// Test hook: until the guard drops, notify's background attaches
    /// (Linux, R1.32) stay queued; one in flight finishes. Created
    /// workspaces meanwhile are `attaching`.
    #[cfg(any(test, feature = "testing"))]
    pub fn hold_attaches(&self) -> crate::watcher::AttachHold {
        self.inner.attaches.hold()
    }

    /// Test hook: notify's background attaches queued or in flight.
    #[cfg(any(test, feature = "testing"))]
    pub fn queued_attaches(&self) -> usize {
        self.inner.attaches.queued()
    }

    /// Test hook: until the guard drops, every snapshot, scheduled or
    /// explicit, waits after it has taken its trigger and its scan permit
    /// and before it scans.
    #[cfg(any(test, feature = "testing"))]
    pub async fn hold_scans(&self) -> ScanHold {
        ScanHold(Arc::clone(&self.inner.scan_hold).write_owned().await)
    }

    /// Test hook: how many snapshots wait at [`Scheduler::hold_scans`]'
    /// hold now.
    #[cfg(any(test, feature = "testing"))]
    pub fn held_scans(&self) -> usize {
        self.inner.held.load(Ordering::SeqCst)
    }

    /// Where a snapshot waits while `Scheduler::hold_scans` (a test hook)
    /// holds it.
    pub(crate) async fn scan_hold_point(&self) {
        #[cfg(any(test, feature = "testing"))]
        {
            self.inner.held.fetch_add(1, Ordering::SeqCst);
            drop(self.inner.scan_hold.read().await);
            self.inner.held.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Test hook: until the guard drops, every write through
    /// `Manager::rewrite` waits after its write (step 4) and before its
    /// follow-ups (step 5), with its workspaces still locked.
    #[cfg(any(test, feature = "testing"))]
    pub async fn hold_follows(&self) -> FollowHold {
        FollowHold(Arc::clone(&self.inner.follow_hold).write_owned().await)
    }

    /// Test hook: how many writes wait at [`Scheduler::hold_follows`]' hold
    /// now.
    #[cfg(any(test, feature = "testing"))]
    pub fn held_follows(&self) -> usize {
        self.inner.held_follows.load(Ordering::SeqCst)
    }

    /// Where a write waits while `Scheduler::hold_follows` (a test hook)
    /// holds it.
    pub(crate) async fn follow_hold_point(&self) {
        #[cfg(any(test, feature = "testing"))]
        {
            self.inner.held_follows.fetch_add(1, Ordering::SeqCst);
            drop(self.inner.follow_hold.read().await);
            self.inner.held_follows.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Test hook: until the guard drops, every write through
    /// `Manager::rewrite` waits after its snapshots (step 3) and before its
    /// write (step 4), with its workspaces locked and no repository thread
    /// job: another client can move a workspace in between.
    #[cfg(any(test, feature = "testing"))]
    pub async fn hold_writes(&self) -> WriteHold {
        WriteHold(Arc::clone(&self.inner.write_hold).write_owned().await)
    }

    /// Test hook: how many writes wait at [`Scheduler::hold_writes`]' hold
    /// now.
    #[cfg(any(test, feature = "testing"))]
    pub fn held_writes(&self) -> usize {
        self.inner.held_writes.load(Ordering::SeqCst)
    }

    pub(crate) async fn write_hold_point(&self) {
        #[cfg(any(test, feature = "testing"))]
        {
            self.inner.held_writes.fetch_add(1, Ordering::SeqCst);
            drop(self.inner.write_hold.read().await);
            self.inner.held_writes.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Test hook: until the guard drops, every request waits after the
    /// snapshot it takes first (`Manager::snapshot_for_read`), with no lock
    /// held: another client can move the workspace before the request's
    /// own job reaches the repository thread (#569).
    #[cfg(any(test, feature = "testing"))]
    pub async fn hold_reads(&self) -> ReadHold {
        ReadHold(Arc::clone(&self.inner.read_hold).write_owned().await)
    }

    /// Test hook: how many requests wait at [`Scheduler::hold_reads`]' hold
    /// now.
    #[cfg(any(test, feature = "testing"))]
    pub fn held_reads(&self) -> usize {
        self.inner.held_reads.load(Ordering::SeqCst)
    }

    /// Where a request waits while `Scheduler::hold_reads` (a test hook)
    /// holds it.
    pub(crate) async fn read_hold_point(&self) {
        #[cfg(any(test, feature = "testing"))]
        {
            self.inner.held_reads.fetch_add(1, Ordering::SeqCst);
            drop(self.inner.read_hold.read().await);
            self.inner.held_reads.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Test hook: until the guard drops, every snapshot of `id` waits after
    /// its scan and before it records anything, with its locks held: an
    /// ancestor's snapshot can commit in between (#91).
    #[cfg(any(test, feature = "testing"))]
    pub async fn hold_commits(&self, id: WorkspaceId) -> CommitHold {
        let lock = Arc::new(tokio::sync::RwLock::new(()));
        let guard = Arc::clone(&lock).write_owned().await;
        *self
            .inner
            .commit_hold
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((id, lock));
        CommitHold(guard)
    }

    /// Test hook: how many snapshots wait at [`Scheduler::hold_commits`]'
    /// hold now.
    #[cfg(any(test, feature = "testing"))]
    pub fn held_commits(&self) -> usize {
        self.inner.held_commits.load(Ordering::SeqCst)
    }

    /// Where a snapshot of `id` waits while `Scheduler::hold_commits` (a
    /// test hook) holds it. Blocks: called on the snapshot's blocking
    /// thread.
    pub(crate) fn commit_hold_point(&self, id: WorkspaceId) {
        #[cfg(any(test, feature = "testing"))]
        {
            let lock = self
                .inner
                .commit_hold
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
                .filter(|(held, _)| *held == id)
                .map(|(_, lock)| Arc::clone(lock));
            if let Some(lock) = lock {
                self.inner.held_commits.fetch_add(1, Ordering::SeqCst);
                drop(lock.blocking_read());
                self.inner.held_commits.fetch_sub(1, Ordering::SeqCst);
            }
        }
        #[cfg(not(any(test, feature = "testing")))]
        let _ = id;
    }

    /// Test hook: until the guard drops, every snapshot of `id` waits after
    /// its commit is adopted and before it records the commit's row, with
    /// its locks held: the repository thread has announced the operation in
    /// between (#496).
    #[cfg(any(test, feature = "testing"))]
    pub async fn hold_records(&self, id: WorkspaceId) -> RecordHold {
        let lock = Arc::new(tokio::sync::RwLock::new(()));
        let guard = Arc::clone(&lock).write_owned().await;
        *self
            .inner
            .record_hold
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((id, lock));
        RecordHold(guard)
    }

    /// Test hook: how many snapshots wait at [`Scheduler::hold_records`]'
    /// hold now.
    #[cfg(any(test, feature = "testing"))]
    pub fn held_records(&self) -> usize {
        self.inner.held_records.load(Ordering::SeqCst)
    }

    /// Where a snapshot of `id` waits while `Scheduler::hold_records` (a
    /// test hook) holds it. Blocks: called on the snapshot's blocking
    /// thread.
    pub(crate) fn record_hold_point(&self, id: WorkspaceId) {
        #[cfg(any(test, feature = "testing"))]
        {
            let lock = self
                .inner
                .record_hold
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
                .filter(|(held, _)| *held == id)
                .map(|(_, lock)| Arc::clone(lock));
            if let Some(lock) = lock {
                self.inner.held_records.fetch_add(1, Ordering::SeqCst);
                drop(lock.blocking_read());
                self.inner.held_records.fetch_sub(1, Ordering::SeqCst);
            }
        }
        #[cfg(not(any(test, feature = "testing")))]
        let _ = id;
    }

    /// Test hook: while set, every snapshot fails after the scan hold,
    /// before it scans, with an I/O error, as on a full disk.
    #[cfg(any(test, feature = "testing"))]
    pub fn fail_scans(&self, fail: bool) {
        self.inner.fail_scans.store(fail, Ordering::SeqCst);
    }

    /// The failure `Scheduler::fail_scans` (a test hook) asks for, if set.
    pub(crate) fn scan_failure(&self) -> Option<std::io::Error> {
        #[cfg(any(test, feature = "testing"))]
        if self.inner.fail_scans.load(Ordering::SeqCst) {
            return Some(std::io::Error::other("scans fail (test hook)"));
        }
        None
    }

    /// Test hook: while set, every carried snapshot's check-out fails after
    /// its commit, as on a full disk (ADR 0039).
    #[cfg(any(test, feature = "testing"))]
    pub fn fail_check_outs(&self, fail: bool) {
        self.inner.fail_check_outs.store(fail, Ordering::SeqCst);
    }

    /// Whether `Scheduler::fail_check_outs` (a test hook) is set.
    pub(crate) fn check_outs_fail(&self) -> bool {
        #[cfg(any(test, feature = "testing"))]
        if self.inner.fail_check_outs.load(Ordering::SeqCst) {
            return true;
        }
        false
    }

    /// Test hook: while set, every snapshot fails to save its working-copy
    /// state, as on a full disk (issue #92).
    #[cfg(any(test, feature = "testing"))]
    pub fn fail_finishes(&self, fail: bool) {
        self.inner.fail_finishes.store(fail, Ordering::SeqCst);
    }

    /// Whether `Scheduler::fail_finishes` (a test hook) is set.
    pub(crate) fn finishes_fail(&self) -> bool {
        #[cfg(any(test, feature = "testing"))]
        if self.inner.fail_finishes.load(Ordering::SeqCst) {
            return true;
        }
        false
    }

    /// Whether automatic snapshots of `ws` are paused.
    pub fn is_paused(&self, ws: WorkspaceId) -> bool {
        self.inner
            .lock_entries()
            .get(&ws)
            .is_some_and(|entry| entry.paused > 0)
    }

    /// The manager, while it exists.
    pub(crate) fn manager(&self) -> Option<Arc<Manager>> {
        self.inner.manager.upgrade()
    }

    /// A scan permit, waiting for one if `watcher.max_concurrent_scans`
    /// are running. Counted in the summary.
    pub(crate) async fn acquire(&self) -> ScanPermit {
        /// Counts a waiter, also when the wait is cancelled.
        struct Waiting<'a>(&'a Inner);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                let mut stats = self.0.lock_stats();
                stats.waiting = stats.waiting.saturating_sub(1);
            }
        }
        let waiting = {
            let mut stats = self.inner.lock_stats();
            stats.waiting += 1;
            stats.window_queued_max = stats.window_queued_max.max(stats.waiting);
            Waiting(&self.inner)
        };
        let begun = Instant::now();
        // The semaphore is never closed.
        let permit = Arc::clone(&self.inner.scans).acquire_owned().await.ok();
        let waited = begun.elapsed();
        drop(waiting);
        {
            let mut stats = self.inner.lock_stats();
            stats.running += 1;
            stats.running_max = stats.running_max.max(stats.running);
            stats.window_wait_max = stats.window_wait_max.max(waited);
        }
        let pool = self.inner.take_pool();
        ScanPermit {
            _permit: permit,
            pool,
            inner: Arc::clone(&self.inner),
            turn: None,
            scanned: true,
        }
    }

    /// Before a scan of a workspace on `watcher` (`kind`; `full`, or
    /// narrowed): for a full scan of a Linux notify workspace that is
    /// watched, gives `permit` back, waits for the inotify turn it shares
    /// with attaches ([`AttachGate::turn`]), and takes a permit again
    /// holding the turn, released with it once the scan is done (R1.32). The
    /// wait holds no permit, so narrowed scans of other workspaces go on.
    /// Otherwise returns `permit` as it is: elsewhere a scan's reads do not
    /// reach the watcher, and a final or shutdown snapshot runs after the
    /// workspace was unwatched or the scheduler stopped.
    pub(crate) async fn full_scan_turn(
        &self,
        mut permit: ScanPermit,
        kind: SnapshotKind,
        full: bool,
        watcher: WatcherKind,
    ) -> ScanPermit {
        let unwatched = matches!(kind, SnapshotKind::Final | SnapshotKind::Shutdown);
        if !full || unwatched || !cfg!(target_os = "linux") || watcher != WatcherKind::Notify {
            return permit;
        }
        // Not a scan: the summary does not count it.
        permit.scanned = false;
        drop(permit);
        let turn = self.inner.attaches.turn().await;
        let mut permit = self.acquire().await;
        permit.turn = turn;
        permit
    }

    /// What a starting snapshot of `ws` covers: clears its dirty mark.
    pub(crate) fn take_trigger(&self, ws: WorkspaceId) -> Trigger {
        let mut entries = self.inner.lock_entries();
        let Some(entry) = entries.get_mut(&ws) else {
            return Trigger::default();
        };
        Trigger {
            first_event: entry.dirty_since.take(),
            ..Trigger::default()
        }
    }

    /// Moves `ws`'s journal into `trigger`, just before its scan: the scan
    /// covers every event so far, so its dirty mark is cleared again.
    pub(crate) fn take_reported(&self, ws: WorkspaceId, trigger: &mut Trigger) {
        let mut entries = self.inner.lock_entries();
        let notify = match entries.get_mut(&ws) {
            Some(entry) => {
                entry.dirty_since = None;
                entry.watcher == WatcherKind::Notify
            }
            None => false,
        };
        let taken = self.inner.journals.take(ws);
        drop(entries);
        trigger.paths = taken.paths;
        trigger.stale = taken.stale;
        trigger.sync = taken.sync;
        trigger.notify = notify;
    }

    /// Records that a snapshot of `ws` ended.
    pub(crate) fn completed(&self, ws: WorkspaceId) {
        if let Some(entry) = self.inner.lock_entries().get_mut(&ws) {
            entry.last_completed = Instant::now();
        }
    }

    /// Records that a full scan of `ws` succeeded: the timer's next one is
    /// `watched_fallback_interval` away (R2.23).
    pub(crate) fn full_completed(&self, ws: WorkspaceId) {
        if let Some(entry) = self.inner.lock_entries().get_mut(&ws) {
            entry.last_full_completed = Instant::now();
        }
    }

    /// Whether `ws` is a notify workspace.
    pub(crate) fn is_notify(&self, ws: WorkspaceId) -> bool {
        self.inner
            .lock_entries()
            .get(&ws)
            .is_some_and(|entry| entry.watcher == WatcherKind::Notify)
    }

    /// Warns once per path about new files a snapshot of `ws` left untracked.
    pub(crate) fn report_untracked(
        &self,
        ws: WorkspaceId,
        untracked: &[(String, UntrackedReasonKind)],
    ) {
        if untracked.is_empty() {
            return;
        }
        let mut entries = self.inner.lock_entries();
        let mut reported = entries
            .get_mut(&ws)
            .map(|entry| &mut entry.untracked_reported);
        for (path, reason) in untracked {
            if reported
                .as_mut()
                .is_some_and(|reported| !reported.insert(path.clone()))
            {
                continue;
            }
            if let UntrackedReasonKind::FileTooLarge { size, max_size } = reason {
                tracing::warn!(
                    workspace_id = %ws,
                    path = %path,
                    size_bytes = size,
                    max_size_bytes = max_size,
                    "new file left untracked: larger than snapshot.max_new_file_size"
                );
            } else {
                tracing::warn!(workspace_id = %ws, path = %path, "new file left untracked");
            }
        }
    }

    /// Runs the post-snapshot hooks.
    pub(crate) fn run_hooks(&self, outcome: &SnapshotOutcome) {
        let hooks = self
            .inner
            .hooks
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        for hook in hooks.iter() {
            hook(outcome);
        }
    }

    /// Watches a tracked workspace again with its current skip list: after
    /// a test changes its spec, or a move (R1.06) changes the spec or
    /// remounts an overlay.
    pub(crate) async fn rewatch(&self, ws: WorkspaceId) {
        if self.is_tracked(ws) {
            self.track(ws, TrackReason::Rewatched).await;
        }
    }
}

/// Holds the scheduler before a watcher's event; see
/// [`Scheduler::hold_events`].
#[cfg(any(test, feature = "testing"))]
#[must_use = "dropping the guard handles the held event at once"]
#[derive(Debug)]
pub struct EventHold(
    #[allow(dead_code, reason = "held for its drop")] tokio::sync::OwnedRwLockWriteGuard<()>,
);

/// Holds every snapshot before its scan; see [`Scheduler::hold_scans`].
#[cfg(any(test, feature = "testing"))]
#[must_use = "dropping the guard lets the held snapshots scan at once"]
#[derive(Debug)]
pub struct ScanHold(
    #[allow(dead_code, reason = "held for its drop")] tokio::sync::OwnedRwLockWriteGuard<()>,
);

/// Holds a workspace's snapshots between their scan and their commit; see
/// [`Scheduler::hold_commits`].
#[cfg(any(test, feature = "testing"))]
#[must_use = "dropping the guard lets the held snapshots commit at once"]
#[derive(Debug)]
pub struct CommitHold(
    #[allow(dead_code, reason = "held for its drop")] tokio::sync::OwnedRwLockWriteGuard<()>,
);

/// Holds a workspace's snapshots after their commit and before they record
/// its row; see [`Scheduler::hold_records`].
#[cfg(any(test, feature = "testing"))]
#[must_use = "dropping the guard lets the held snapshots record at once"]
#[derive(Debug)]
pub struct RecordHold(
    #[allow(dead_code, reason = "held for its drop")] tokio::sync::OwnedRwLockWriteGuard<()>,
);

/// Holds every request after its read snapshot
/// (`Manager::snapshot_for_read`); see [`Scheduler::hold_reads`].
#[cfg(any(test, feature = "testing"))]
#[must_use = "dropping the guard lets the held requests go on at once"]
#[derive(Debug)]
pub struct ReadHold(
    #[allow(dead_code, reason = "held for its drop")] tokio::sync::OwnedRwLockWriteGuard<()>,
);

/// Holds every write between its snapshots and its write; see
/// [`Scheduler::hold_writes`].
#[cfg(any(test, feature = "testing"))]
#[must_use = "dropping the guard lets the held writes write at once"]
#[derive(Debug)]
pub struct WriteHold(
    #[allow(dead_code, reason = "held for its drop")] tokio::sync::OwnedRwLockWriteGuard<()>,
);

/// Holds every write before its follow-ups; see [`Scheduler::hold_follows`].
#[cfg(any(test, feature = "testing"))]
#[must_use = "dropping the guard lets the held writes follow at once"]
#[derive(Debug)]
pub struct FollowHold(
    #[allow(dead_code, reason = "held for its drop")] tokio::sync::OwnedRwLockWriteGuard<()>,
);

/// The error of [`Scheduler::snapshot_now`].
pub type SnapshotFailure = ManagerError;

/// Holds off automatic snapshots of one workspace; see
/// [`Scheduler::pause`].
#[must_use = "dropping the guard resumes automatic snapshots at once"]
#[derive(Debug)]
pub struct PauseGuard {
    inner: Option<Weak<Inner>>,
    ws: WorkspaceId,
}

impl Drop for PauseGuard {
    fn drop(&mut self) {
        let Some(inner) = self.inner.as_ref().and_then(Weak::upgrade) else {
            return;
        };
        if let Some(entry) = inner.lock_entries().get_mut(&self.ws) {
            entry.paused = entry.paused.saturating_sub(1);
        }
    }
}

/// Holds off automatic snapshots of every workspace; see
/// [`Scheduler::pause_all`].
#[must_use = "dropping the guard resumes automatic snapshots at once"]
#[derive(Debug)]
pub struct AllPauseGuard {
    inner: Weak<Inner>,
}

impl Drop for AllPauseGuard {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.upgrade() {
            inner.paused_all.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// A scan slot and its thread pool; released on drop.
pub(crate) struct ScanPermit {
    _permit: Option<OwnedSemaphorePermit>,
    pool: Option<Arc<rayon::ThreadPool>>,
    inner: Arc<Inner>,
    /// The inotify turn, for a full scan of a Linux notify workspace
    /// ([`Scheduler::full_scan_turn`]).
    turn: Option<OwnedSemaphorePermit>,
    /// Whether the summary counts it as a scan when it drops: not a permit
    /// given back to wait for the turn.
    scanned: bool,
}

impl ScanPermit {
    /// The slot's own rayon pool, or `None` (the global pool) if one could
    /// not be built.
    pub(crate) fn pool(&self) -> Option<Arc<rayon::ThreadPool>> {
        self.pool.clone()
    }
}

impl Drop for ScanPermit {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.take() {
            self.inner.lock_pools().push(pool);
        }
        drop(self.turn.take());
        let mut stats = self.inner.lock_stats();
        stats.running = stats.running.saturating_sub(1);
        if self.scanned {
            stats.window_scans += 1;
        }
    }
}

impl Inner {
    /// [`Scheduler::track`]'s work, on the calling thread.
    fn track(&self, ws: WorkspaceId, reason: TrackReason) {
        let Some(manager) = self.manager.upgrade() else {
            return;
        };
        let Some(entry) = manager.entry(ws) else {
            return;
        };
        let record = entry.record();
        let kind = record.watcher;
        let defer = reason == TrackReason::Created;
        // A retried or rewatched workspace that was released stays released.
        let still_tracked = matches!(reason, TrackReason::Retried | TrackReason::Rewatched);
        let tracked = self.lock_entries().contains_key(&ws);
        if still_tracked && !tracked {
            return;
        }
        // Events carry real paths (`/private/tmp` on macOS for `/tmp`).
        let root =
            std::fs::canonicalize(&entry.paths.root).unwrap_or_else(|_| entry.paths.root.clone());
        let sync_dir = (kind == WatcherKind::Notify)
            .then(|| sync_dir(&manager.config.paths.repo_dir(record.repo_id), ws))
            .and_then(|dir| match prepare_sync_dir(&dir) {
                Ok(dir) => Some(dir),
                Err(error) => {
                    // Reads of it walk (`not-synced`).
                    tracing::warn!(workspace_id = %ws, path = %dir.display(), %error, "cannot prepare the sync directory");
                    None
                }
            });
        let generation = {
            let mut entries = self.lock_entries();
            if still_tracked && !entries.contains_key(&ws) {
                return;
            }
            let entry = entries.entry(ws).or_insert_with(|| Entry {
                watcher: kind,
                dirty_since: None,
                task: false,
                last_completed: Instant::now(),
                last_full_completed: Instant::now(),
                paused: 0,
                untracked_reported: HashSet::new(),
                retry: None,
                generation: 0,
            });
            entry.generation += 1;
            let generation = entry.generation;
            // Writes made before a restart, between a release's untrack and
            // its abort, or while a move rewatched were never reported. jj
            // keeps a Watchman workspace's clock in its tree state, so its
            // next scan is narrowed by jj anyway. A retry leaves the journal
            // `not-watched`, which already makes its first successful scan
            // full, and a failed retry must not look like a restart.
            let stale = match reason {
                TrackReason::Created | TrackReason::Retried => None,
                _ if kind == WatcherKind::Notify => Some(WalkReason::WatchRestarted),
                _ => None,
            };
            self.journals.track(
                ws,
                root.clone(),
                kind == WatcherKind::Notify,
                sync_dir,
                stale,
            );
            generation
        };
        let spec = entry.spec();
        let skip = skip_prefixes(&root, &spec.excludes, &spec.mounts);
        let watcher = self.watcher(kind);
        if still_tracked && self.stop.is_cancelled() {
            return;
        }
        let outcome = if self.refuse_watches.load(Ordering::Relaxed) {
            Err(WatchError::Unavailable(kind.as_str()))
        } else {
            watcher.watch(ws, &root, skip, defer)
        };
        if still_tracked && !self.settle_watch(ws, &watcher, generation, reason) {
            return;
        }
        match outcome {
            Err(error) => {
                log_watch_failure(ws, &root, kind, &error, reason == TrackReason::Retried);
                self.set_watched(ws, false);
                manager.mark_watch_failed(&entry);
                let now = Instant::now();
                if let Some(entry) = self.lock_entries().get_mut(&ws) {
                    entry.watch_down(&self.config, now);
                }
            }
            // The health hook reports the outcome, and a full scan follows.
            // Until it has run, writes made before the watch was up are
            // unreported: the journal is `not-watched`, so every scan is
            // full, on the short fallback.
            // Not `set_watched(false)`: the attach may already have come up
            // and said so.
            Ok(Attach::Pending) => self.journals.pending(ws),
            Ok(Attach::Attached) => {
                if let Some(entry) = self.lock_entries().get_mut(&ws) {
                    entry.retry = None;
                }
                self.set_watched(ws, true);
                manager.clear_watch_failed(&entry);
                if reason == TrackReason::Retried {
                    tracing::info!(
                        workspace_id = %ws,
                        watcher = kind.as_str(),
                        "workspace watch re-attached"
                    );
                }
            }
        }
    }

    /// After a retried or rewatched watch returned, whether it still owns
    /// the outcome. A racing untrack is unwatched; a newer track owns the
    /// outcome, and for a retry a restore that re-tracked meanwhile gets its
    /// watch put back.
    fn settle_watch(
        &self,
        ws: WorkspaceId,
        watcher: &Arc<dyn Watcher>,
        generation: u64,
        reason: TrackReason,
    ) -> bool {
        let current = self.lock_entries().get(&ws).map(|entry| entry.generation);
        match current {
            // An untrack raced the track: leave the workspace alone.
            None => {
                let _ = watcher.unwatch(ws);
                if reason == TrackReason::Retried {
                    // A restore may have re-tracked ws while unwatch waited:
                    // the check is under the lock so it cannot miss a fresh
                    // watch.
                    let restored = self.lock_entries().contains_key(&ws);
                    if restored {
                        self.track(ws, TrackReason::Rewatched);
                    }
                }
                false
            }
            // A newer track owns the outcome; a retry re-tracks once.
            Some(current) if current != generation => {
                if reason == TrackReason::Retried {
                    self.track(ws, TrackReason::Rewatched);
                }
                false
            }
            Some(_) => true,
        }
    }

    /// Records whether `ws`'s watch is working.
    fn set_watched(&self, ws: WorkspaceId, watched: bool) {
        self.journals.set_watch(ws, watched);
    }

    fn lock_entries(&self) -> std::sync::MutexGuard<'_, HashMap<WorkspaceId, Entry>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_stats(&self) -> std::sync::MutexGuard<'_, Stats> {
        self.stats.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_last_retry(&self) -> std::sync::MutexGuard<'_, Option<(Instant, Duration)>> {
        self.last_retry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_tasks(&self) -> std::sync::MutexGuard<'_, JoinSet<()>> {
        self.tasks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_pools(&self) -> std::sync::MutexGuard<'_, Vec<Arc<rayon::ThreadPool>>> {
        self.pools.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The watcher of `kind`, starting it if this is its first use. One
    /// that cannot start is logged once and replaced by a [`NoWatcher`].
    fn watcher(&self, kind: WatcherKind) -> Arc<dyn Watcher> {
        let mut watchers = lock(&self.watchers);
        if let Some(watcher) = watchers.get(&kind) {
            return Arc::clone(watcher);
        }
        let started = new_watcher(
            kind,
            &self.config,
            self.events_tx.clone(),
            Arc::clone(&self.health),
            Arc::clone(&self.creates),
            Arc::clone(&self.attaches),
            Arc::clone(&self.journals),
        );
        let watcher: Arc<dyn Watcher> = match started {
            Ok(watcher) => Arc::from(watcher),
            Err(error) => {
                tracing::error!(
                    watcher = kind.as_str(),
                    error = %ErrorChain(&error),
                    "cannot start the filesystem watcher; its workspaces are snapshotted on the \
                     fallback timer only"
                );
                Arc::new(NoWatcher { kind })
            }
        };
        watchers.insert(kind, Arc::clone(&watcher));
        watcher
    }

    /// An idle scan pool, building one if none is idle. Never more pools
    /// than permits exist, since each permit holds at most one.
    fn take_pool(&self) -> Option<Arc<rayon::ThreadPool>> {
        if let Some(pool) = self.lock_pools().pop() {
            return Some(pool);
        }
        let built = rayon::ThreadPoolBuilder::new()
            .num_threads(self.pool_threads)
            .thread_name(|i| format!("reef-scan-{i}"))
            .build();
        match built {
            Ok(pool) => Some(Arc::new(pool)),
            Err(error) => {
                tracing::warn!(
                    error = %ErrorChain(&error),
                    "cannot build a scan thread pool; using the global pool"
                );
                None
            }
        }
    }

    /// The scheduling loop.
    async fn run(
        self: Arc<Self>,
        mut events: mpsc::Receiver<WatchEvent>,
        shutdown: CancellationToken,
    ) {
        let period = (self.config.min_interval / 2).clamp(Duration::from_millis(10), MAX_TICK);
        let mut tick = tokio::time::interval(period);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut summary = tokio::time::interval_at(
            tokio::time::Instant::now() + SUMMARY_INTERVAL,
            SUMMARY_INTERVAL,
        );
        // Without a watcher the channel is closed from the start; the timers
        // still run.
        let mut events_open = true;
        loop {
            tokio::select! {
                () = shutdown.cancelled() => break,
                () = self.stop.cancelled() => break,
                event = events.recv(), if events_open => match event {
                    Some(event) => {
                        #[cfg(any(test, feature = "testing"))]
                        {
                            self.held_events.fetch_add(1, Ordering::SeqCst);
                            drop(self.event_hold.read().await);
                        }
                        self.on_event(&event);
                        #[cfg(any(test, feature = "testing"))]
                        self.held_events.fetch_sub(1, Ordering::SeqCst);
                    }
                    None => events_open = false,
                },
                _ = tick.tick() => self.start_due(),
                _ = summary.tick() => self.log_summary(),
            }
        }
        tracing::debug!("snapshot scheduler stopped");
    }

    fn on_event(&self, event: &WatchEvent) {
        if self.drop_events.load(Ordering::Relaxed) {
            return;
        }
        self.record_event(event);
    }

    /// Marks the event's workspace dirty. notify's tap already journaled
    /// its paths, ahead of the debouncer; a Watchman event's are journaled
    /// here (jj narrows its scans, so they only count), and one that starts
    /// over marks the journal `events-lost` (see the module docs).
    fn record_event(&self, event: &WatchEvent) {
        // Build output changes without snapshots, never without events
        // (#272): the disk loop walks the workspace again.
        if let Some(manager) = self.manager.upgrade() {
            manager.disk().mark_dirty(event.workspace);
        }
        let mut entries = self.lock_entries();
        // Events for an untracked workspace (released, or racing its
        // unwatch) are ignored.
        let Some(entry) = entries.get_mut(&event.workspace) else {
            return;
        };
        entry.dirty_since.get_or_insert(event.at);
        if entry.watcher == WatcherKind::Watchman {
            if event.everything {
                self.journals.lost(event.workspace);
            }
            for path in &event.paths {
                self.journals
                    .record(event.workspace, path, journal::Change::Any);
            }
        }
    }

    /// Starts every snapshot that is due: dirty workspaces past
    /// `min_interval`, and clean ones past their fallback interval (see the
    /// module docs).
    fn start_due(self: &Arc<Self>) {
        if self.stop.is_cancelled() || self.paused_all.load(Ordering::SeqCst) > 0 {
            return;
        }
        let now = Instant::now();
        let watched_fallback = self
            .config
            .watched_fallback_interval
            .max(self.config.fallback_interval);
        let stale = self.journals.stale_set();
        let mut due = Vec::new();
        let can_retry = !self.rewatching.load(Ordering::Acquire)
            && self
                .lock_last_retry()
                .is_none_or(|(end, took)| end.checked_add(took).is_none_or(|ready| now >= ready));
        let mut retry = None;
        {
            let mut entries = self.lock_entries();
            for (ws, entry) in entries.iter_mut() {
                if entry.task || entry.paused > 0 {
                    continue;
                }
                let since = now.saturating_duration_since(entry.last_completed);
                let since_full = now.saturating_duration_since(entry.last_full_completed);
                let fresh = !stale.contains(ws);
                let idle_due = if fresh {
                    since_full >= watched_fallback && since >= self.config.min_interval
                } else {
                    since >= self.config.fallback_interval
                };
                let fallback = match entry.dirty_since {
                    // A busy notify workspace still gets the timer's full scan.
                    Some(_) if since >= self.config.min_interval => {
                        entry.watcher == WatcherKind::Notify && since_full >= watched_fallback
                    }
                    None if idle_due => true,
                    _ => continue,
                };
                entry.task = true;
                due.push((*ws, fallback));
            }
            if can_retry {
                retry = pick_retry(&mut entries, &self.config, now);
            }
        }
        let mut tasks = self.lock_tasks();
        while tasks.try_join_next().is_some() {}
        for (ws, fallback) in due {
            let inner = Arc::clone(self);
            tasks.spawn(async move { inner.run_task(ws, fallback).await });
        }
        if let Some(ws) = retry
            && !self.rewatching.swap(true, Ordering::AcqRel)
        {
            let inner = Arc::clone(self);
            tasks.spawn(async move {
                /// Clears the daemon-wide retry flag and records the retry's
                /// duty cycle however the retry ends.
                struct RetryDone<'a> {
                    inner: &'a Inner,
                    begun: Instant,
                }
                impl Drop for RetryDone<'_> {
                    fn drop(&mut self) {
                        let ended = Instant::now();
                        *self.inner.lock_last_retry() =
                            Some((ended, ended.duration_since(self.begun)));
                        self.inner.rewatching.store(false, Ordering::Release);
                    }
                }
                let _done = RetryDone {
                    inner: &inner,
                    begun: Instant::now(),
                };
                let retry_inner = Arc::clone(&inner);
                if let Err(error) =
                    tokio::task::spawn_blocking(move || retry_inner.track(ws, TrackReason::Retried))
                        .await
                {
                    tracing::error!(workspace_id = %ws, %error, "watch retry task failed");
                }
            });
        }
    }

    async fn run_task(self: Arc<Self>, ws: WorkspaceId, fallback: bool) {
        /// Clears the entry's task flag however the task ends, so a panic
        /// does not stop the workspace's scheduled snapshots for good.
        struct TaskDone<'a>(&'a Inner, WorkspaceId);
        impl Drop for TaskDone<'_> {
            fn drop(&mut self) {
                if let Some(entry) = self.0.lock_entries().get_mut(&self.1) {
                    entry.task = false;
                }
            }
        }
        let _done = TaskDone(&self, ws);
        let ran = match self.manager.upgrade() {
            Some(manager) => manager.scheduled_snapshot(ws, fallback).await,
            None => Scheduled::Skipped,
        };
        if ran != Scheduled::Skipped
            && let Some(entry) = self.lock_entries().get_mut(&ws)
        {
            entry.last_completed = Instant::now();
        }
    }

    fn log_summary(&self) {
        if self.lock_entries().is_empty() {
            return;
        }
        let (scans, queued_max, wait_max) = {
            let mut stats = self.lock_stats();
            let window = (
                stats.window_scans,
                stats.window_queued_max,
                stats.window_wait_max,
            );
            stats.window_scans = 0;
            stats.window_queued_max = stats.waiting;
            stats.window_wait_max = Duration::ZERO;
            window
        };
        // R1.23 parses this line from the log; keep its shape.
        tracing::info!(
            "watcher summary: scans={scans} queued_max={queued_max} wait_max_ms={}",
            wait_max.as_millis()
        );
    }
}

/// Logs a watch that failed to attach: a retry at `debug`, a first attach at
/// `warn`.
fn log_watch_failure(
    ws: WorkspaceId,
    root: &Path,
    kind: WatcherKind,
    error: &WatchError,
    retried: bool,
) {
    if retried {
        tracing::debug!(
            workspace_id = %ws,
            path = %root.display(),
            watcher = kind.as_str(),
            error = %ErrorChain(error),
            "cannot watch the workspace; it is snapshotted on the fallback timer only"
        );
    } else {
        tracing::warn!(
            workspace_id = %ws,
            path = %root.display(),
            watcher = kind.as_str(),
            error = %ErrorChain(error),
            "cannot watch the workspace; it is snapshotted on the fallback timer only"
        );
    }
}

/// The scheduler's [`HealthHook`]: marks or clears `watch-failed` on a
/// tracked workspace, and its entry's `watched`, as its watch goes down or
/// comes up.
fn health_hook(inner: Weak<Inner>) -> HealthHook {
    Arc::new(move |ws, healthy| {
        let Some(inner) = inner.upgrade() else {
            return;
        };
        {
            let mut entries = inner.lock_entries();
            let Some(entry) = entries.get_mut(&ws) else {
                return;
            };
            if healthy {
                entry.retry = None;
            } else {
                entry.watch_down(&inner.config, Instant::now());
            }
        }
        inner.journals.set_watch(ws, healthy);
        let Some(manager) = inner.manager.upgrade() else {
            return;
        };
        let Some(entry) = manager.entry(ws) else {
            return;
        };
        // A release untracks first, but a report already past the check
        // above must not mark a row on its way out.
        if entry.record().state != crate::model::WorkspaceState::Active {
            return;
        }
        if healthy {
            manager.clear_watch_failed(&entry);
        } else {
            manager.mark_watch_failed(&entry);
        }
    })
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A notify workspace's sync directory (R2.23): `<repo dir>/sync/<id>`,
/// beside `wc/` and outside the root, so no cookie enters the agent's tree.
pub(crate) fn sync_dir(repo_dir: &Path, ws: WorkspaceId) -> PathBuf {
    repo_dir.join("sync").join(ws.as_hex())
}

/// Creates `dir` (`0700`) or empties it of a crash's cookies; returns it
/// canonical, as the watchers report paths.
fn prepare_sync_dir(dir: &Path) -> std::io::Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt as _;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    for entry in std::fs::read_dir(dir)? {
        let _ = std::fs::remove_file(entry?.path());
    }
    std::fs::canonicalize(dir)
}

impl Manager {
    /// Clears `attention = 'watch-failed'` from `entry` once it is watched
    /// again (a later start, a raised limit); failures are logged.
    pub(crate) fn clear_watch_failed(&self, entry: &crate::workspace::WorkspaceEntry) {
        if entry.record().attention != Some(crate::model::Attention::WatchFailed) {
            return;
        }
        let id = entry.paths.id;
        match self.db().set_workspace_attention(id, None, None) {
            Ok(()) => entry.set_attention(None),
            Err(error) => {
                tracing::error!(workspace_id = %id, error = %ErrorChain(&error), "cannot clear the workspace's mark");
            }
        }
    }

    /// Marks `entry` as unwatched (`attention = 'watch-failed'`) in the
    /// database and the loaded row; failures are logged. Another mark
    /// (`stale-recovered`, R1.20's store marks) is kept rather than replaced:
    /// a Watchman restart marks and clears every Watchman workspace, and
    /// would otherwise erase it.
    pub(crate) fn mark_watch_failed(&self, entry: &crate::workspace::WorkspaceEntry) {
        let id = entry.paths.id;
        let attention = Some(crate::model::Attention::WatchFailed);
        let current = entry.record().attention;
        if current == attention {
            return;
        }
        if let Some(other) = current {
            tracing::debug!(
                workspace_id = %id,
                attention = other.as_str(),
                "watch failed; keeping the workspace's other mark"
            );
            return;
        }
        match self.db().set_workspace_attention(id, attention, None) {
            Ok(()) => entry.set_attention(attention),
            Err(error) => {
                tracing::error!(workspace_id = %id, error = %ErrorChain(&error), "cannot mark the workspace");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace(n: u8) -> WorkspaceId {
        format!("{n:016x}").parse().expect("workspace id")
    }

    /// Several due retries: `start_due` starts only the earliest due one and
    /// bumps only its attempt and due time, leaving every other due entry
    /// untouched so a stable map order cannot starve any workspace.
    #[tokio::test]
    async fn start_due_bumps_only_the_retry_it_starts() {
        let config = WatcherSection {
            backend: WatcherBackend::Watchman,
            fallback_interval: Duration::from_secs(2),
            watched_fallback_interval: Duration::from_hours(1),
            ..WatcherSection::default()
        };
        let scheduler = Scheduler::new(&config, 1, Weak::new());
        let test_now = Instant::now();
        let mut originals = HashMap::new();
        let winner = {
            let mut entries = scheduler.inner.lock_entries();
            for n in 1..=6 {
                entries.insert(
                    workspace(n),
                    Entry {
                        watcher: WatcherKind::Notify,
                        dirty_since: None,
                        task: false,
                        last_completed: test_now,
                        last_full_completed: test_now,
                        paused: 0,
                        untracked_reported: HashSet::new(),
                        retry: None,
                        generation: 1,
                    },
                );
            }
            // The earliest due is last in iteration order, so every entry
            // before it is a provisional candidate that must not be bumped.
            let keys: Vec<_> = entries.keys().copied().collect();
            let mut winner = None;
            for (i, ws) in keys.iter().enumerate() {
                let offset = u64::try_from(i + 1).expect("small index") * 10;
                let due = test_now
                    .checked_sub(Duration::from_millis(offset))
                    .unwrap_or(test_now);
                let retry = Retry { attempt: 0, due };
                entries.get_mut(ws).expect("entry").retry = Some(retry);
                originals.insert(*ws, retry);
                winner = Some(*ws);
            }
            winner.expect("a winner")
        };
        let before = Instant::now();
        scheduler.inner.start_due();
        let entries = scheduler.inner.lock_entries();
        for (ws, entry) in entries.iter() {
            let retry = entry.retry.expect("retry");
            if *ws == winner {
                assert_eq!(retry.attempt, 1, "the earliest due retry started");
                assert!(retry.due > before, "only the winner's due moved forward");
            } else {
                assert_eq!(
                    Some(&retry),
                    originals.get(ws),
                    "{ws} was not started or bumped"
                );
            }
        }
    }
}
