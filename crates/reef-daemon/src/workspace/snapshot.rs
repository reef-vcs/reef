//! The snapshot pipeline (R1.13): every snapshot of a workspace, explicit or
//! scheduled, runs [`Manager::run_snapshot`] with the workspace's scan lock
//! held.
//!
//! 1. (async) Ask the repository thread for its head, reloaded first if an
//!    operation was written outside the daemon. Take a scan permit, and the
//!    journal of paths reported
//!    since the last scan, which a watcher snapshot or a synced read of a
//!    notify workspace narrows its scan to (R1.30, R2.23, see
//!    [`crate::snapshot`]).
//! 2. (blocking) Lock the jj handle, point it at that head, and
//!    `begin_snapshot`: lock the working copy, check freshness, scan. If the
//!    working copy is ahead of the head (the `jj` CLI ran on the registered
//!    root), reload the repository thread at head and try once more.
//! 3. (repository thread) If the scan changed anything, `commit_snapshot` and
//!    record its provenance (R3.04); its result becomes the thread's head.
//!    The workspaces its rebase of descendants moved are queued to follow
//!    (#91, #202, ADR 0084). Recording provenance before the head is adopted
//!    keeps it in place before the operation's event wakes the assignment
//!    follower (#496).
//! 4. (blocking) Update the row and index the operation as a local snapshot
//!    (R1.16), then save the working-copy state at the new operation (or at
//!    the head, when nothing was committed). A snapshot carried onto a
//!    commit Reef moved the workspace to (issue #80, ADR 0039, ADR 0084)
//!    first checks the new commit out, so the row names it only once the
//!    files are its.
//! 5. (async) Log; when the working-copy commit moved, check the mounted
//!    stores' lockfiles against the commit (R1.20, on the repository
//!    thread), so the answer to an explicit snapshot already carries the
//!    mark; then run the post-snapshot hooks.
//!
//! Both rows are written before the working-copy state, as R1.16 requires
//! of its index row, so a crash between the two leaves rows naming an
//! operation that exists.
//!
//! # Reads from the status index (R2.23, ADR 0048)
//!
//! [`Manager::snapshot_for_read`] answers every read that snapshots first.
//! A notify workspace syncs with its watcher, then: a scan that took the
//! journal after that sync covers the read; a stale journal, or a sync that
//! timed out, walks the tree; nothing dirty, and the row at the view's
//! working-copy commit, takes no snapshot at all; otherwise a snapshot
//! narrowed to the journal's paths. A Watchman workspace snapshots as
//! before, narrowed by jj's own synced query. A full scan of a notify
//! workspace whose journal was fresh reports any change the journal did not
//! name, as a miss.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError};
use std::time::Instant;

use futures::FutureExt as _;
use reef_lib::error::ErrorChain;
use reef_lib::jj::revset::Destinations;
use reef_lib::jj::rewrite::WorkingCopy;
use reef_lib::jj::snapshot::UntrackedReasonKind;
use reef_lib::jj::{
    ChangeIdHex, CommitIdHex, FullScanReason, IgnoreSources, OpKind, OpMeta, OperationIdHex,
    ReadonlyRepo, Repo, ScannedTree, SnapshotCommit, SnapshotError, Unfinished, commit_snapshot,
};
use reef_lib::telemetry::elapsed_ms;
use tracing::Instrument as _;

use crate::remote::tokens::Use;

use super::{Manager, ManagerError, SnapshotSpec, WorkspaceEntry, base_moves};

/// What [`Manager::snapshot_for_read`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadSnapshot {
    /// Nothing changed since the last scan (R2.23): nothing was scanned or
    /// recorded.
    Clean,
    /// It snapshotted; the outcome says whether anything was recorded.
    Taken(SnapshotOutcome),
    /// A scan since the read arrived covers it.
    Covered,
}

/// Where a read's view of the files came from (R2.23).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadSource {
    /// A full scan, with `[status_index] enabled = false`.
    Snapshot,
    /// The index: no snapshot, or one of the journal's paths alone.
    Index,
    /// A walk of the tree, and why.
    Walk(WalkReason),
}

impl ReadSource {
    fn of(walk_reason: Option<WalkReason>) -> Self {
        walk_reason.map_or(Self::Index, Self::Walk)
    }
}

/// [`Manager::snapshot_for_read`]'s answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadAnswer {
    /// What it did.
    pub snapshot: ReadSnapshot,
    /// Where the files came from.
    pub source: ReadSource,
}
use crate::backend::BackendError;
use crate::db::Db;
use crate::model::{Attention, RepoId, Timestamp, WorkspaceId, WorkspaceRecord, WorkspaceState};
use crate::snapshot::index::{self, SnapshotEntry};
use crate::snapshot::journal::covered;
use crate::snapshot::{
    ScanPermit, Scheduled, SnapshotKind, SnapshotOutcome, Trigger, WalkReason, description,
};
use crate::workspace::ScanMark;

/// Changed paths a full scan compares with its journal; past this many the
/// rest are not checked for misses.
const MISS_CHECK_LIMIT: usize = 10_000;

/// Missed paths a warning names.
const MISSES_LOGGED: usize = 10;

/// The per-workspace ignore file, in gitignore syntax, at the workspace root.
pub const REEFIGNORE: &str = ".reefignore";

/// What the blocking half of a snapshot did.
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent facts the outcome and its log line report"
)]
struct Ran {
    recorded: Recorded,
    /// `Some` when the commit made the change divergent.
    diverged: Option<Diverged>,
    adopted: bool,
    recovered: bool,
    /// The landed commit a new change was started on (issue #248).
    started_on: Option<CommitIdHex>,
    updated_files: u32,
    untracked: Vec<(String, UntrackedReasonKind)>,
    /// jj's scan.
    scan_ms: u64,
    /// Its working-copy lock and tree-state reload.
    load_ms: u64,
    /// Its walk of the files.
    walk_ms: u64,
    /// It covered only the reported paths.
    narrowed: bool,
    /// Why it did not, when it did not.
    full_reason: Option<FullScanReason>,
    /// It was carried onto a write's commit; `conflict`: with a conflict.
    carried: bool,
    conflict: bool,
    /// Other workspaces whose commit its rebase of descendants moved,
    /// descendants first: each follows with a snapshot of its own (#91,
    /// #202), and carries the notice that this snapshot moved its base
    /// (#424).
    moved: Vec<MovedCopy>,
}

/// A workspace a commit's rebase of descendants moved, with its working
/// copy on either side: what the follow records and what it checks out.
pub(super) struct MovedCopy {
    /// The moved workspace.
    pub(super) id: WorkspaceId,
    /// Its working copy before the move.
    pub(super) before: WorkingCopy,
    /// And after it.
    pub(super) after: WorkingCopy,
    /// This snapshot owes its follow: it marked the workspace first, so it
    /// is the one to snapshot it. A move it did not mark still shows in the
    /// notice.
    pub(super) follow: bool,
}

/// Who moved the workspaces a snapshot's rebase of descendants moved, for
/// their notices (#424).
pub(super) struct MovedBy {
    /// The repository.
    pub(super) repo: RepoId,
    /// The workspace that was snapshotted.
    pub(super) workspace: WorkspaceId,
    /// Its owner, untrusted text.
    pub(super) owner: String,
    /// The snapshot's operation, full hex.
    pub(super) operation: String,
    /// The snapshot's change.
    pub(super) change: String,
}

/// What a divergent snapshot's workspace had of its own, for its log line.
/// Who moved its commit is not known here.
#[derive(Clone, Copy)]
enum Diverged {
    /// Files that differ from those of the commit it rewrote.
    Edited,
    /// The same files.
    Clean,
    /// The two commits could not be compared.
    Unread,
}

impl Diverged {
    fn of(committed: &SnapshotCommit) -> Self {
        let Some(rewrote) = &committed.rewrote else {
            return Self::Unread;
        };
        let changed =
            reef_lib::jj::diff::changed_paths(&committed.repo, rewrote, &committed.commit_id, 1);
        match pollster::block_on(changed) {
            Ok(paths) if paths.is_empty() => Self::Clean,
            Ok(_) => Self::Edited,
            Err(error) => {
                tracing::warn!(error = %ErrorChain(&error), "cannot compare a divergent snapshot with the commit it rewrote");
                Self::Unread
            }
        }
    }
}

/// Whether the snapshot wrote an operation.
enum Recorded {
    Committed(SnapshotCommit),
    Unchanged {
        /// The head the scan ran at.
        head_op: OperationIdHex,
        /// The view's working-copy commit there.
        wc_commit: CommitIdHex,
        /// Its change.
        wc_change: ChangeIdHex,
    },
}

impl Manager {
    /// Snapshots a workspace's files into its working-copy commit, after
    /// any snapshot in flight. `description` names the operation; empty
    /// for the default of `kind`. `agent` is the operation's `reef.agent`;
    /// `None` for the workspace's owner (R2.03). See
    /// [`crate::snapshot::Scheduler::snapshot_now`].
    #[tracing::instrument(skip_all, fields(workspace_id = %id, kind = kind.as_str()))]
    pub async fn snapshot(
        &self,
        id: WorkspaceId,
        kind: SnapshotKind,
        description: &str,
        agent: Option<String>,
    ) -> Result<SnapshotOutcome, ManagerError> {
        let description = if description.is_empty() {
            self::description(kind, id, None)
        } else {
            description.to_owned()
        };
        self.snapshot_with(id, kind, description, agent).await
    }

    /// [`Manager::snapshot`] with the description decided. A `Final` or
    /// `Shutdown` snapshot also runs on a `releasing` workspace.
    ///
    /// Runs as its own task: a caller that stops waiting (an RPC whose client
    /// disconnected) must not cut a snapshot between its commit and the row
    /// update and hooks that follow it.
    pub(crate) async fn snapshot_with(
        &self,
        id: WorkspaceId,
        kind: SnapshotKind,
        description: String,
        agent: Option<String>,
    ) -> Result<SnapshotOutcome, ManagerError> {
        let manager = self
            .scheduler
            .manager()
            .ok_or(ManagerError::NotLoaded(id))?;
        let task = async move {
            manager
                .snapshot_detached(id, kind, description, agent)
                .await
        };
        crate::old_ids::spawn(task.instrument(tracing::Span::current())).await?
    }

    async fn snapshot_detached(
        &self,
        id: WorkspaceId,
        kind: SnapshotKind,
        description: String,
        agent: Option<String>,
    ) -> Result<SnapshotOutcome, ManagerError> {
        let releasing_ok = matches!(kind, SnapshotKind::Final | SnapshotKind::Shutdown);
        let entry = self.loaded_entry(id, releasing_ok)?;
        let _scan = entry.scan_lock.lock().await;
        // A release may have finished while this waited.
        let record = entry.record();
        let state = record.state;
        let allowed =
            state == WorkspaceState::Active || (releasing_ok && state == WorkspaceState::Releasing);
        if !allowed {
            return Err(ManagerError::NotActive {
                id,
                repo: record.repo_id,
                state,
            });
        }
        self.snapshot_locked(&entry, kind, description, agent).await
    }

    /// The snapshot a read of `id` takes first (R2.02), from the status
    /// index (R2.23, see the module docs): none when nothing changed, else
    /// an explicit one with the default description, narrowed to the
    /// journal's paths unless the index cannot answer. A scan since the
    /// read `arrived` that covers every write the client finished before
    /// sending it is enough, so concurrent reads of one workspace cost at
    /// most two scans. With `[status_index] enabled = false`, a full scan.
    /// Runs as its own task, as [`Manager::snapshot`]. `slot` is a remote
    /// request's token slot, held until the task ends (#614); `None` for a
    /// local or background caller.
    pub async fn snapshot_for_read(
        &self,
        id: WorkspaceId,
        arrived: Instant,
        agent: Option<String>,
        slot: Option<Use>,
    ) -> Result<ReadAnswer, ManagerError> {
        let manager = self
            .scheduler
            .manager()
            .ok_or(ManagerError::NotLoaded(id))?;
        #[cfg(any(test, feature = "testing"))]
        let _caller_gone = crate::testing::snapshot_caller(&self.scheduler);
        let task = async move {
            // A remote request's token slot stays held until its read
            // snapshot ends, even if the client resets the request first
            // (#614).
            let _slot = slot;
            manager.read_snapshot(id, arrived, agent).await
        };
        let answer = crate::old_ids::spawn(task.instrument(tracing::Span::current())).await?;
        self.scheduler.read_hold_point().await;
        answer
    }

    async fn read_snapshot(
        &self,
        id: WorkspaceId,
        arrived: Instant,
        agent: Option<String>,
    ) -> Result<ReadAnswer, ManagerError> {
        let index = &self.config.file.status_index;
        let entry = self.loaded_entry(id, false)?;
        let notify = index.enabled && self.scheduler.is_notify(id);
        let journals = Arc::clone(self.scheduler.journals());
        // Outside the scan lock: a scan in flight need not end first. A
        // stale journal walks anyway, and says why, even if a scan that
        // began before the read arrived takes the journal first.
        let stale = journals.peek(id).stale;
        let synced = if notify && stale.is_none() {
            journals.sync(id, arrived, index.sync_timeout).await
        } else {
            None
        };
        let _scan = entry.scan_lock.lock().await;
        let mark = *entry
            .last_scan
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(mark) = mark {
            // Synced: a scan that took the journal after the cookie. Not:
            // a full scan that began after the read arrived.
            let covered = match synced {
                Some(sync) => (mark.sync >= sync).then_some(None),
                None => mark
                    .last_full
                    .filter(|(began, _)| *began > arrived)
                    .map(|(_, reason)| reason),
            };
            if let Some(walk_reason) = covered {
                let source = if !index.enabled {
                    ReadSource::Snapshot
                } else if synced.is_some() {
                    ReadSource::Index
                } else {
                    ReadSource::of(walk_reason)
                };
                return Ok(ReadAnswer {
                    snapshot: ReadSnapshot::Covered,
                    source,
                });
            }
        }
        let record = entry.record();
        if record.state != WorkspaceState::Active {
            return Err(ManagerError::NotActive {
                id,
                repo: record.repo_id,
                state: record.state,
            });
        }
        let peek = journals.peek(id);
        let walk = if notify && synced.is_none() {
            Some(peek.stale.or(stale).unwrap_or(WalkReason::NotSynced))
        } else {
            None
        };
        if notify && walk.is_none() && peek.stale.is_none() && peek.empty && !entry.owes_snapshot()
        {
            let head = self.workspace_head(&entry, true).await?;
            let at_view = reef_lib::jj::view_wc_commit(&head, &id.jj_workspace_name())
                .is_some_and(|wc| wc.as_str() == record.commit_id);
            if at_view {
                return Ok(ReadAnswer {
                    snapshot: ReadSnapshot::Clean,
                    source: ReadSource::Index,
                });
            }
        }
        let kind = SnapshotKind::Explicit;
        let mut trigger = self.scheduler.take_trigger(id);
        trigger.from_events = notify && walk.is_none();
        trigger.walk = walk;
        let outcome = self
            .snapshot_triggered(&entry, kind, description(kind, id, None), agent, trigger)
            .await?;
        let source = if index.enabled {
            ReadSource::of(outcome.walk_reason)
        } else {
            ReadSource::Snapshot
        };
        Ok(ReadAnswer {
            snapshot: ReadSnapshot::Taken(outcome),
            source,
        })
    }

    /// While the daemon shuts down, after the scheduler and the lease
    /// expiry loop have stopped: snapshots every workspace with watcher
    /// events not yet snapshotted (`kind = shutdown`), concurrently up to
    /// `watcher.max_concurrent_scans`. Leases are untouched; a restart gives
    /// them the restart grace. Failures are logged. Returns how many ran.
    pub async fn shutdown_snapshots(&self) -> usize {
        let dirty = self.scheduler.dirty();
        let kind = SnapshotKind::Shutdown;
        let snapshots = dirty.iter().map(|&id| async move {
            match self
                .snapshot_with(id, kind, description(kind, id, None), None)
                .await
            {
                Ok(_) => true,
                Err(error) => {
                    tracing::warn!(workspace_id = %id, error = %ErrorChain(&error), "shutdown snapshot failed");
                    false
                }
            }
        });
        let taken = futures::future::join_all(snapshots)
            .await
            .into_iter()
            .filter(|ok| *ok)
            .count();
        if !dirty.is_empty() {
            tracing::info!(
                dirty_count = dirty.len(),
                snapshot_count = taken,
                "shutdown snapshots taken"
            );
        }
        taken
    }

    /// A snapshot with the entry's scan lock already held; `agent` as
    /// [`Manager::snapshot`]'s.
    pub(super) async fn snapshot_locked(
        &self,
        entry: &Arc<WorkspaceEntry>,
        kind: SnapshotKind,
        description: String,
        agent: Option<String>,
    ) -> Result<SnapshotOutcome, ManagerError> {
        let trigger = self.scheduler.take_trigger(entry.paths.id);
        self.snapshot_triggered(entry, kind, description, agent, trigger)
            .await
    }

    /// [`Manager::snapshot_locked`] with its trigger taken.
    async fn snapshot_triggered(
        &self,
        entry: &Arc<WorkspaceEntry>,
        kind: SnapshotKind,
        description: String,
        agent: Option<String>,
        trigger: Trigger,
    ) -> Result<SnapshotOutcome, ManagerError> {
        let id = entry.paths.id;
        let outcome = self
            .run_snapshot(entry, kind, description, agent, trigger)
            .await;
        self.scheduler.completed(id);
        outcome
    }

    /// A watcher (or, with `fallback`, a fallback timer) snapshot, from the
    /// scheduler. Failures are logged; the next event or the fallback timer
    /// retries, the timer at its short interval after a failure.
    pub(crate) async fn scheduled_snapshot(&self, id: WorkspaceId, fallback: bool) -> Scheduled {
        let Some(entry) = self.entry(id) else {
            return Scheduled::Skipped;
        };
        let _scan = entry.scan_lock.lock().await;
        // A releasing workspace's final snapshot is the release's, and a
        // pause taken while this waited holds it off; the events stay
        // marked for after the pause.
        if entry.record().state != WorkspaceState::Active || self.scheduler.is_paused(id) {
            return Scheduled::Skipped;
        }
        let mut trigger = self.scheduler.take_trigger(id);
        trigger.from_events = !fallback;
        if trigger.first_event.is_none() && !fallback {
            // An explicit snapshot covered the events while this waited.
            return Scheduled::Skipped;
        }
        if !fallback && self.scheduler.is_notify(id) {
            let peek = self.scheduler.journals().peek(id);
            if peek.stale.is_none() && peek.empty && !entry.owes_snapshot() {
                // A read's snapshot took the journal ahead of this event,
                // which the debouncer held back (R2.23).
                return Scheduled::Taken;
            }
        }
        let kind = SnapshotKind::Watcher;
        let ran = self
            .run_snapshot(&entry, kind, description(kind, id, None), None, trigger)
            .await;
        match ran {
            Ok(_) => return Scheduled::Taken,
            Err(ManagerError::NotLoaded(_)) => {
                // Its jj handle could not be reopened at start; logged then.
                tracing::debug!(workspace_id = %id, "watcher snapshot skipped: not loaded");
            }
            Err(ManagerError::Snapshot(error @ SnapshotError::RepoBehind { .. })) => {
                tracing::warn!(
                    workspace_id = %id,
                    error = %ErrorChain(&error),
                    "working copy is still ahead after reloading; retrying on the next trigger"
                );
            }
            Err(error) => {
                // The workspace's edits since its last snapshot are not in
                // the store (a full disk, R1.23); the next trigger retries.
                tracing::error!(workspace_id = %id, error = %ErrorChain(&error), "watcher snapshot failed");
            }
        }
        Scheduled::Failed
    }

    /// The pipeline; see the module docs. A failure marks the journal it
    /// took `snapshot-failed`, since its paths are gone (R2.23).
    async fn run_snapshot(
        &self,
        entry: &Arc<WorkspaceEntry>,
        kind: SnapshotKind,
        description: String,
        agent: Option<String>,
        trigger: Trigger,
    ) -> Result<SnapshotOutcome, ManagerError> {
        let taken = AtomicBool::new(false);
        let ran = self
            .run_pipeline(entry, kind, description, agent, trigger, &taken)
            .await;
        if ran.is_err() && taken.load(Ordering::Relaxed) {
            self.scheduler.journals().failed(entry.paths.id);
        }
        ran
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one snapshot's steps in order; the full-scan turn (R1.32) tipped it over"
    )]
    async fn run_pipeline(
        &self,
        entry: &Arc<WorkspaceEntry>,
        kind: SnapshotKind,
        description: String,
        agent: Option<String>,
        mut trigger: Trigger,
        taken: &AtomicBool,
    ) -> Result<SnapshotOutcome, ManagerError> {
        let begun = Instant::now();
        let started = trigger.first_event.unwrap_or(begun);
        let record = entry.record();
        let id = record.id;
        let meta = OpMeta::new(OpKind::Snapshot, description)
            .snapshot_kind(kind.as_str())
            .workspace(id.as_hex())
            .agent(reef_lib::jj::oplog::agent_or(agent, &record.owner));
        // The head first: a permit is a scan slot, not held while the
        // repository thread is busy. This snapshot does what a follow
        // queued before that head would (#202), so the mark is cleared in
        // the job that reads it; a commit that moves the workspace later
        // queues another.
        let slot = Arc::clone(entry);
        let (head, ()) = self
            .workspace_head_with(entry, true, move || {
                slot.follow_pending.store(false, Ordering::Release);
            })
            .await?;
        let unfinished = entry.unfinished();
        let permit = self.scheduler.acquire().await;
        self.scheduler.scan_hold_point().await;
        let scan_failure = self.scheduler.scan_failure();
        let fail_check_out = self.scheduler.check_outs_fail();
        let fail_finish = self.scheduler.finishes_fail();
        self.scheduler.take_reported(id, &mut trigger);
        taken.store(true, Ordering::Relaxed);
        let full = trigger.prefixes().is_none();
        let permit = self
            .scheduler
            .full_scan_turn(permit, kind, full, record.watcher)
            .await;
        let destinations = self.db.landing_destinations(record.repo_id)?;
        let ran = {
            let entry = Arc::clone(entry);
            let db = Arc::clone(&self.db);
            let expected = record.commit_id.parse::<CommitIdHex>().ok();
            let reefignore = entry.paths.root.join(REEFIGNORE);
            let spec = entry.spec();
            let prefixes = trigger.prefixes().map(<[PathBuf]>::to_vec);
            let provenance = self.provenance.get().cloned();
            let manager = self.scheduler.manager();
            tokio::task::spawn_blocking(move || {
                let mut pipeline = Pipeline {
                    entry: &entry,
                    db: &db,
                    id,
                    kind,
                    expected: expected.as_ref(),
                    reefignore: &reefignore,
                    spec: &spec,
                    meta: &meta,
                    prefixes: prefixes.as_deref(),
                    unfinished,
                    fail_check_out,
                    fail_finish,
                    provenance,
                    manager,
                    destinations: &destinations,
                };
                let ran = pipeline.run(head, permit, scan_failure);
                if ran.is_ok() {
                    // The files are the row's commit's again.
                    entry.set_unfinished(None);
                }
                ran
            })
            .await??
        };
        self.scheduler.report_untracked(id, &ran.untracked);

        let (changed, adopted, divergent, recovered, op_id, commit_id, change_id, rewrote) =
            match &ran.recorded {
                // The row, in the database and in memory, was written by the
                // blocking half before the working-copy state.
                Recorded::Committed(committed) => (
                    true,
                    false,
                    committed.divergent,
                    ran.recovered,
                    committed.op_id.clone(),
                    committed.commit_id.clone(),
                    committed.change_id.to_string(),
                    committed.rewrote.clone(),
                ),
                Recorded::Unchanged {
                    head_op,
                    wc_commit,
                    wc_change,
                } => {
                    self.follow_view(entry, wc_commit, wc_change)?;
                    let (op, commit) = (head_op.clone(), wc_commit.clone());
                    (
                        false,
                        ran.adopted,
                        false,
                        false,
                        op,
                        commit,
                        wc_change.to_string(),
                        None,
                    )
                }
            };
        let outcome = SnapshotOutcome {
            workspace: id,
            kind,
            changed,
            adopted,
            divergent,
            recovered,
            started_on: ran.started_on.clone(),
            op_id,
            commit_id,
            change_id,
            rewrote,
            carried: ran.carried,
            latency_ms: elapsed_ms(started),
            paths_count: trigger.paths_count(),
            narrowed: ran.narrowed,
            scan_ms: ran.scan_ms,
            load_ms: ran.load_ms,
            walk_ms: ran.walk_ms,
            walk_reason: walk_reason(&trigger, &ran),
        };
        log_outcome(
            &outcome,
            ran.diverged,
            record.repo_id,
            (ran.updated_files, ran.conflict),
            trigger.stale,
            begun,
        );
        let full = !ran.narrowed;
        // Not after a read that could not sync: its journal is known to lag.
        if full && trigger.notify && trigger.stale.is_none() && trigger.walk.is_none() {
            self.check_misses(entry, &trigger, &outcome, ran.carried)
                .await;
        }
        self.verify_stores(entry, &outcome).await;
        self.follow_moved(
            ran.moved,
            MovedBy {
                repo: record.repo_id,
                workspace: id,
                owner: record.owner.clone(),
                operation: outcome.op_id.to_string(),
                change: outcome.change_id.clone(),
            },
        );
        self.scheduler.run_hooks(&outcome);
        // A full scan that succeeded saw every write made before it began;
        // a narrowed one, every path journaled when it took the journal
        // (R2.02, R2.23).
        {
            let mut mark = entry
                .last_scan
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let last_full = match (*mark, full) {
                (_, true) => Some((begun, outcome.walk_reason)),
                (Some(mark), false) => mark.last_full,
                (None, false) => None,
            };
            *mark = Some(ScanMark {
                sync: trigger.sync,
                last_full,
            });
        }
        if full {
            self.scheduler.full_completed(id);
        }
        Ok(outcome)
    }

    /// After a full scan of a notify workspace that took a fresh journal:
    /// counts and logs each change it recorded that no journaled path
    /// covers, neither one it took nor one reported since, after a sync
    /// for events still in flight (see the module docs).
    async fn check_misses(
        &self,
        entry: &Arc<WorkspaceEntry>,
        trigger: &Trigger,
        outcome: &SnapshotOutcome,
        carried: bool,
    ) {
        let (Some(from), false, false) = (&outcome.rewrote, outcome.recovered, carried) else {
            return;
        };
        let id = entry.paths.id;
        let Ok(head) = self.workspace_head(entry, false).await else {
            return;
        };
        let to = outcome.commit_id.clone();
        let from = from.clone();
        let changed = tokio::task::spawn_blocking(move || {
            pollster::block_on(reef_lib::jj::diff::changed_paths(
                &head,
                &from,
                &to,
                MISS_CHECK_LIMIT,
            ))
        })
        .await;
        let Ok(Ok(changed)) = changed else {
            return;
        };
        let journals = self.scheduler.journals();
        let uncovered = |paths: Vec<String>| -> Vec<String> {
            paths
                .into_iter()
                .filter(|path| {
                    let path = Path::new(path);
                    !covered(trigger.paths.iter(), path) && !journals.covers(id, path)
                })
                .collect()
        };
        let mut missed = uncovered(changed);
        if missed.is_empty() {
            return;
        }
        // Events of writes made during the scan may still be on their way;
        // without a sync, or once the journal went stale, nothing is known.
        let timeout = self.config.file.status_index.sync_timeout;
        if journals.sync(id, Instant::now(), timeout).await.is_none() {
            return;
        }
        missed = uncovered(missed);
        if missed.is_empty() || journals.peek(id).stale.is_some() {
            return;
        }
        journals.add_misses(u64::try_from(missed.len()).unwrap_or(u64::MAX));
        tracing::warn!(
            workspace_id = %id,
            missed_count = missed.len(),
            paths = ?missed.iter().take(MISSES_LOGGED).collect::<Vec<_>>(),
            "status index missed changes"
        );
    }
}

impl Manager {
    /// After a snapshot's commit, in the same repository-thread job: the
    /// Reef workspaces other than `skip`, on other changes, whose
    /// working-copy commit the commit's rebase of descendants moved,
    /// descendants first, each marked as owed a follow. Those not marked
    /// already are returned, to follow. A workspace a write has paused is
    /// among them: its follow waits for the write, which may have read the
    /// view before this commit. Nothing is handed to the workspace: its
    /// snapshot reads who moved it from the operation log (ADR 0084).
    /// Failures are logged; the workspace then follows at its next
    /// snapshot.
    pub(super) async fn moved_by(
        &self,
        before: &ReadonlyRepo,
        committed: &SnapshotCommit,
        skip: &str,
    ) -> Vec<MovedCopy> {
        let moved = match reef_lib::jj::rewrite::moved_working_copies(before, &committed.repo, skip)
            .await
        {
            Ok(moved) => moved,
            Err(error) => {
                tracing::warn!(error = %ErrorChain(&error), "cannot read the working copies a snapshot moved");
                return Vec::new();
            }
        };
        moved
            .into_iter()
            // Another workspace on the same change is ADR 0018's: it adopts,
            // or diverges, at its own next snapshot, and is no base move.
            .filter(|(_, now)| now.change_id != committed.change_id)
            .filter_map(|(was, now)| {
                let id = now.workspace.strip_prefix("reef-")?.parse().ok()?;
                let entry = self.entry(id)?;
                Some(MovedCopy {
                    id,
                    before: was,
                    after: now,
                    follow: !entry.follow_pending.swap(true, Ordering::AcqRel),
                })
            })
            .collect()
    }

    /// Records the notice of each workspace in `moved`, then snapshots the
    /// ones this snapshot owes a follow, in order: an idle one checks its
    /// new tree out (#202), a busy one carries its edits onto it (#91). The
    /// notice (#424) names `by`: the workspace, its owner, the operation and
    /// the change whose snapshot moved them. Runs as its own task, off the
    /// repository thread.
    fn follow_moved(&self, moved: Vec<MovedCopy>, by: MovedBy) {
        if moved.is_empty() {
            return;
        }
        let Some(manager) = self.scheduler.manager() else {
            return;
        };
        let task = async move {
            for moved in moved {
                let id = moved.id;
                // A snapshot of it that loaded a head since has followed.
                let owed = moved.follow
                    && manager
                        .entry(id)
                        .is_some_and(|entry| entry.follow_pending.swap(false, Ordering::AcqRel));
                if owed {
                    let kind = SnapshotKind::Explicit;
                    if let Err(error) = manager
                        .snapshot_with(id, kind, description(kind, id, None), None)
                        .await
                    {
                        tracing::info!(workspace_id = %id, error = %ErrorChain(&error), "cannot follow a rebased commit now; the workspace follows at its next snapshot");
                    }
                }
                // After the follow: a snapshot that carried the workspace's
                // edits rewrote its commit again, and the notice's `to` is
                // where it is now.
                let to = manager
                    .entry(id)
                    .map(|entry| entry.record().commit_id)
                    .filter(|commit| commit != moved.before.commit_id.as_str())
                    .unwrap_or_else(|| moved.after.commit_id.to_string());
                base_moves::record(
                    &manager.db,
                    &base_moves::BaseMove {
                        repo: by.repo,
                        workspace: id,
                        by_workspace: Some(by.workspace),
                        by_owner: &by.owner,
                        kind: reef_api::v1::OperationKind::Snapshot,
                        operation_id: &by.operation,
                        below_change: &by.change,
                        from_commit: moved.before.commit_id.as_str(),
                        to_commit: &to,
                    },
                );
            }
        };
        crate::old_ids::spawn(task.instrument(tracing::Span::current()));
    }

    /// Points the row, in the database and in memory, at the view's
    /// working-copy commit after an unchanged snapshot, if it moved: the
    /// workspace adopted another's rewrite of the shared commit, or the view
    /// moved it (`jj abandon`).
    pub(super) fn follow_view(
        &self,
        entry: &WorkspaceEntry,
        wc_commit: &CommitIdHex,
        wc_change: &ChangeIdHex,
    ) -> Result<(), ManagerError> {
        let record = entry.record();
        if wc_commit.as_str() == record.commit_id && wc_change.as_str() == record.change_id {
            return Ok(());
        }
        self.db
            .set_workspace_commit(record.id, wc_change.as_str(), wc_commit.as_str(), None)?;
        entry.update_record(|record| {
            record.commit_id = wc_commit.to_string();
            record.change_id = wc_change.to_string();
        });
        Ok(())
    }
}

/// The blocking half of a snapshot, with the jj handle locked.
struct Pipeline<'a> {
    entry: &'a Arc<WorkspaceEntry>,
    db: &'a Arc<Db>,
    id: WorkspaceId,
    kind: SnapshotKind,
    expected: Option<&'a CommitIdHex>,
    reefignore: &'a Path,
    spec: &'a SnapshotSpec,
    meta: &'a OpMeta,
    /// What to narrow the scan to; `None` scans everything.
    prefixes: Option<&'a [PathBuf]>,
    /// The workspace's last carried commit, if its check-out failed.
    unfinished: Option<Unfinished>,
    /// `Scheduler::fail_check_outs` (a test hook).
    fail_check_out: bool,
    /// `Scheduler::fail_finishes` (a test hook).
    fail_finish: bool,
    /// Records each committed snapshot's provenance (R3.04).
    provenance: Option<Arc<crate::provenance::Provenance>>,
    /// Queues the follows of the workspaces a commit's rebase of
    /// descendants moves (#91, #202).
    manager: Option<Arc<Manager>>,
    /// The repository's landing destinations when the scan began: a
    /// commit landed on one gets the scan as a new change, as on `trunk()`
    /// (#479). The commit reads them again.
    destinations: &'a Destinations,
}

impl Pipeline<'_> {
    /// `begin_snapshot` on the scan slot's rayon pool, so jj-lib's directory
    /// jobs stay there.
    fn begin<'r>(
        &self,
        repo: &'r mut Repo,
        sources: &IgnoreSources<'_>,
        permit: &ScanPermit,
    ) -> Result<reef_lib::jj::PendingSnapshot<'r>, SnapshotError> {
        fn scan<'r>(
            repo: &'r mut Repo,
            (expected, unfinished): (Option<&CommitIdHex>, Option<&Unfinished>),
            sources: &IgnoreSources<'_>,
            prefixes: Option<&[PathBuf]>,
            destinations: &Destinations,
        ) -> Result<reef_lib::jj::PendingSnapshot<'r>, SnapshotError> {
            pollster::block_on(repo.begin_snapshot(
                expected,
                unfinished,
                sources,
                prefixes,
                destinations,
            ))
        }
        let (expected, prefixes) = ((self.expected, self.unfinished.as_ref()), self.prefixes);
        let destinations = self.destinations;
        match permit.pool() {
            Some(pool) => {
                pool.install(move || scan(repo, expected, sources, prefixes, destinations))
            }
            None => scan(repo, expected, sources, prefixes, destinations),
        }
    }

    /// Steps 2 to 4. The scan permit is released once the scan is done.
    /// `scan_failure` is `Scheduler::fail_scans` (a test hook).
    fn run(
        &mut self,
        head: Arc<ReadonlyRepo>,
        permit: ScanPermit,
        scan_failure: Option<std::io::Error>,
    ) -> Result<Ran, ManagerError> {
        let root = &self.entry.paths.root;
        refuse_symlinked_root(root)?;
        // An overlay whose mount is gone would scan as empty.
        self.entry.backend.check_materialized(&self.entry.paths)?;
        let entry = Arc::clone(self.entry);
        let mut guard = entry.jj.lock().unwrap_or_else(PoisonError::into_inner);
        let repo = guard.as_mut().ok_or(ManagerError::NotLoaded(self.id))?;
        if let Some(source) = scan_failure {
            let path = root.clone();
            return Err(BackendError::Io {
                op: "scan",
                path,
                source,
            }
            .into());
        }
        let sources = IgnoreSources {
            reefignore: Some(self.reefignore),
            excludes: &self.spec.excludes,
            mounts: &self.spec.mounts,
        };
        repo.set_head(head);
        let behind = match self.begin(repo, &sources, &permit) {
            Ok(pending) => {
                // The commit job runs on the repository thread's current
                // store, which may have reopened while this scan wrote. Make
                // the objects this handle wrote durable first (ADR 0128
                // decisions 8 and 9).
                pending.flush_reef_cache()?;
                drop(permit);
                let (ran, new_head) = self.record(pending);
                if let Some(new_head) = new_head {
                    repo.set_head(new_head);
                }
                return ran;
            }
            Err(SnapshotError::RepoBehind { kind, wc_op, .. }) => (kind, wc_op),
            Err(error) => return Err(error.into()),
        };
        // The working copy moved past the head between `refresh` and the
        // scan (the `jj` CLI on this workspace): reload the repository
        // thread at head and try once more.
        tracing::info!(
            workspace_id = %self.id,
            op_id = %behind.1,
            "working copy is ahead of the daemon's head ({:?}); reloading",
            behind.0
        );
        let head = self.reload()?;
        repo.set_head(head);
        let pending = self.begin(repo, &sources, &permit)?;
        pending.flush_reef_cache()?;
        drop(permit);
        let (ran, new_head) = self.record(pending);
        if let Some(new_head) = new_head {
            repo.set_head(new_head);
        }
        ran
    }

    /// The repository thread's head, reloaded.
    fn reload(&self) -> Result<Arc<ReadonlyRepo>, ManagerError> {
        pollster::block_on(self.entry.repo.call_async(move |head| {
            async move {
                head.reload().await?;
                Ok::<_, ManagerError>(head.readonly())
            }
            .boxed_local()
        }))?
    }

    /// Steps 3 and 4: commit if anything changed, update the row, and save
    /// the working-copy state. Returns, beside the result, the head to load
    /// the jj handle at: the committed operation's, even when a later step
    /// failed, so the next snapshot finds the working copy stale rather than
    /// building a sibling of an operation that exists.
    fn record(
        &self,
        mut pending: reef_lib::jj::PendingSnapshot<'_>,
    ) -> (Result<Ran, ManagerError>, Option<Arc<ReadonlyRepo>>) {
        if let Some(manager) = &self.manager {
            manager.scheduler.commit_hold_point(self.id);
        }
        let adopted = pending.adopted();
        let mut updated_files = pending.updated_files();
        let millis =
            |time: std::time::Duration| u64::try_from(time.as_millis()).unwrap_or(u64::MAX);
        let scan_ms = millis(pending.scan_time());
        let load_ms = millis(pending.load_time());
        let walk_ms = millis(pending.walk_time());
        let narrowed = pending.narrowed();
        let full_reason = pending.full_reason();
        let untracked = pending.untracked().to_vec();
        if !pending.changed() {
            let head_op = pending.head_op().clone();
            let (Some(wc_commit), Some(wc_change)) =
                (pending.wc_commit().cloned(), pending.wc_change().cloned())
            else {
                // Unchanged implies the view had a working-copy commit.
                let error =
                    reef_lib::jj::repo::ReadError::NoWorkingCopyCommit(self.id.jj_workspace_name());
                return (Err(error.into()), None);
            };
            let ran = self.finish(pending, &head_op).map(|()| Ran {
                recorded: Recorded::Unchanged {
                    head_op,
                    wc_commit,
                    wc_change,
                },
                adopted,
                diverged: None,
                recovered: false,
                started_on: None,
                updated_files,
                untracked,
                scan_ms,
                load_ms,
                walk_ms,
                narrowed,
                full_reason,
                carried: false,
                conflict: false,
                moved: Vec::new(),
            });
            return (ran, None);
        }

        let plan = pending.plan().clone();
        let recovered = plan.recover.is_some();
        let mut meta = self.meta.clone();
        if let Some(started) = &plan.started_on {
            // Issue #248: say so in the operation's description.
            meta.description = format!(
                "{} (new change on {}, which is on {})",
                meta.description,
                started.commit.short(),
                started.head
            );
        }
        let Committed {
            commit: committed,
            moved,
            carried,
            scanned,
        } = match self.commit(plan, meta) {
            Ok(committed) => committed,
            Err(error) => return (Err(error), None),
        };
        if let Some(manager) = &self.manager {
            manager.scheduler.record_hold_point(self.id);
        }
        let conflict = carried.is_some() && committed.tree_id.is_none();
        let started_on = committed.started_on.clone();
        let new_head = Some(Arc::clone(&committed.repo));
        if carried.is_some() {
            // The commit has the write's changes, which are not on disk yet:
            // the row moves to it only once they are.
            match self.check_out_carried(&mut pending, &committed, carried.clone(), scanned.clone())
            {
                Ok(files) => updated_files = files,
                Err(error) => return (Err(error), new_head),
            }
        }
        let row = record_commit(self.db, self.entry, self.kind, &committed, recovered);
        let finished = self.finish(pending, &committed.op_id);
        // Only words a log line: after the row, so a panic here cannot lose
        // its divergent mark.
        let diverged = committed.divergent.then(|| Diverged::of(&committed));
        let ran = row.and(finished).map(|()| Ran {
            recorded: Recorded::Committed(committed),
            diverged,
            adopted: false,
            recovered,
            started_on,
            updated_files,
            untracked,
            scan_ms,
            load_ms,
            walk_ms,
            narrowed,
            full_reason,
            carried: carried.is_some(),
            conflict,
            moved,
        });
        (ran, new_head)
    }
}

/// What [`Pipeline::commit`] wrote.
struct Committed {
    commit: SnapshotCommit,
    /// The other workspaces it moved, to follow (#91, #202), and to tell
    /// (#424).
    moved: Vec<MovedCopy>,
    /// `Some(disk)`: the commit has files that are not on disk yet, the
    /// tree the scan read being `disk`: the scan was carried onto a write's
    /// commit, or merged onto an ancestor's rebase of its commit.
    carried: Option<ScannedTree>,
    /// The tree the scan read on disk before reading conflicts back, when it
    /// did: what [`Unfinished`] keeps beside `carried` (issue #574).
    scanned: Option<ScannedTree>,
}

impl Pipeline<'_> {
    /// Step 3: commits `plan` on the repository thread, which records its
    /// provenance and adopts the new head, and hands carries to the
    /// workspaces it moved (#91, #202). When an ancestor's snapshot rebased
    /// the commit the plan rewrites after the scan, the plan is merged onto
    /// the rebased commit
    /// ([`onto_moved`](reef_lib::jj::snapshot::onto_moved)) rather than
    /// diverging the change.
    fn commit(
        &self,
        plan: reef_lib::jj::SnapshotPlan,
        meta: OpMeta,
    ) -> Result<Committed, ManagerError> {
        let manager = self.manager.clone();
        let name = self.id.jj_workspace_name();
        let record = self.entry.record();
        let (db, repo_id) = (Arc::clone(self.db), record.repo_id);
        let provenance = self.provenance.clone();
        let (workspace_id, kind) = (self.id, self.kind.as_str());
        let committed = pollster::block_on(self.entry.repo.call_async(move |head| {
            async move {
                let before = Arc::clone(head.repo.head());
                // Read on the repository thread, where a land operation is
                // written after its landing's row: a first landing since
                // the scan began is seen.
                let destinations = db.landing_destinations(repo_id)?;
                let plan = match moved_to(&before, &plan, &name).await? {
                    Some(to) => reef_lib::jj::snapshot::onto_moved(&before, &plan, &to).await?,
                    None => plan,
                };
                let committed = commit_snapshot(&before, &plan, &meta, &destinations).await?;
                // Before the head is adopted and the repository thread
                // announces the operation: a follower woken by it finds the
                // resolving session's record (#496).
                record_provenance(
                    provenance.as_deref(),
                    &record,
                    workspace_id,
                    kind,
                    &committed,
                    head.repo.backend_kind(),
                );
                // The next job starts from this operation (R1.03). A reload
                // is not needed: nothing else in the daemon writes, and
                // `refresh` catches anything outside it.
                head.adopt(Arc::clone(&committed.repo));
                let mut moved = Vec::new();
                if let Some(manager) = &manager {
                    // In this job: a snapshot of a moved workspace that
                    // loads this head clears the mark set here.
                    moved = manager.moved_by(&before, &committed, &name).await;
                }
                Ok::<_, ManagerError>(Committed {
                    commit: committed,
                    moved,
                    carried: plan.carried,
                    scanned: plan.scanned,
                })
            }
            .boxed_local()
        }));
        match committed {
            Ok(committed) => committed,
            Err(error) => Err(error.into()),
        }
    }

    /// Saves the working-copy state at `op_id`, unless
    /// `Scheduler::fail_finishes` (a test hook) drops it unsaved.
    fn finish(
        &self,
        pending: reef_lib::jj::PendingSnapshot<'_>,
        op_id: &OperationIdHex,
    ) -> Result<(), ManagerError> {
        if self.fail_finish {
            return Err(BackendError::Io {
                op: "save the working-copy state",
                path: self.entry.paths.root.clone(),
                source: std::io::Error::other("finishes fail (test hook)"),
            }
            .into());
        }
        pollster::block_on(pending.finish(op_id)).map_err(ManagerError::from)
    }

    /// A carried snapshot's check-out of `committed`, between its commit and
    /// its row (ADR 0039). When it fails, the workspace's next snapshot
    /// merges again over `base`, the tree this one took, which gives this
    /// commit back with any edits made since.
    fn check_out_carried(
        &self,
        pending: &mut reef_lib::jj::PendingSnapshot<'_>,
        committed: &SnapshotCommit,
        base: Option<ScannedTree>,
        scanned: Option<ScannedTree>,
    ) -> Result<u32, ManagerError> {
        let checked_out = if self.fail_check_out {
            Err(ManagerError::from(BackendError::Io {
                op: "check out",
                path: self.entry.paths.root.clone(),
                source: std::io::Error::other("check-outs fail (test hook)"),
            }))
        } else {
            pollster::block_on(pending.check_out_carried(&committed.repo, &committed.commit_id))
                .map_err(ManagerError::from)
        };
        if checked_out.is_err()
            && let Some(disk) = base
        {
            let scanned = scanned.unwrap_or_else(|| disk.clone());
            self.entry.set_unfinished(Some(Unfinished {
                commit: committed.commit_id.clone(),
                disk,
                scanned,
            }));
        }
        checked_out
    }
}

/// The view's commit for workspace `name` at `head`, when Reef moved
/// `plan.rewrite_of` there after the scan (an ancestor's snapshot that
/// rebased it, a describe below it), read from the operation log (ADR
/// 0084). `None` for a plan that diverges, recovers or starts a new change,
/// when the view's commit is the plan's, and when the move is not Reef's
/// (ADR 0018).
async fn moved_to(
    head: &ReadonlyRepo,
    plan: &reef_lib::jj::SnapshotPlan,
    name: &str,
) -> Result<Option<CommitIdHex>, SnapshotError> {
    if plan.divergent || plan.recover.is_some() || plan.started_on.is_some() {
        return Ok(None);
    }
    let Some(now) = reef_lib::jj::repo::view_wc_commit(head, name) else {
        return Ok(None);
    };
    if now == plan.rewrite_of {
        return Ok(None);
    }
    let moved = reef_lib::jj::snapshot::moved_by_reef(head, name, &plan.rewrite_of).await?;
    Ok(moved.then_some(now))
}

/// Refuses a root replaced by a symlink, which a scan would follow, taking
/// whatever it points at into the change (RX.01).
fn refuse_symlinked_root(root: &Path) -> Result<(), BackendError> {
    if std::fs::symlink_metadata(root).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Err(BackendError::RootIsSymlink(root.to_owned()));
    }
    Ok(())
}

/// Records `committed`'s provenance (R3.04), which never fails the snapshot.
/// Runs on the repository thread before the snapshot's head is adopted and
/// announced, so a reader woken by the operation finds the record (#496).
fn record_provenance(
    provenance: Option<&crate::provenance::Provenance>,
    record: &WorkspaceRecord,
    workspace_id: WorkspaceId,
    kind: &str,
    committed: &SnapshotCommit,
    backend: reef_lib::jj::BackendKind,
) {
    let Some(provenance) = provenance else {
        return;
    };
    provenance.record(&crate::provenance::record::Commit {
        at: crate::provenance::session::For {
            repo_id: record.repo_id,
            workspace_id,
            owner: &record.owner,
            remote_token_id: record.remote_token_id.as_deref(),
        },
        commit_id: committed.commit_id.as_str(),
        change_id: committed.change_id.as_str(),
        tree_id: committed.tree_id.as_deref(),
        backend,
        kind,
        recorded_at: Timestamp::from(committed.end_time),
    });
}

/// Writes a committed snapshot to the workspace's row, in the database and
/// in memory: commit, change, last snapshot, and the divergent or recovered
/// marks; then indexes the operation as a local snapshot of `kind` (R1.16).
/// The loaded row follows the operation even if the database write fails,
/// since the operation exists either way.
fn record_commit(
    db: &Db,
    entry: &WorkspaceEntry,
    kind: SnapshotKind,
    committed: &SnapshotCommit,
    recovered: bool,
) -> Result<(), ManagerError> {
    let now = Timestamp::now();
    entry.update_record(|record| {
        record.commit_id = committed.commit_id.to_string();
        record.change_id = committed.change_id.to_string();
        record.last_snapshot_op = Some(committed.op_id.to_string());
        record.last_snapshot_at = Some(now);
        if committed.divergent {
            record.divergent = true;
            record.attention = Some(Attention::Divergent);
        } else if recovered {
            record.divergent = false;
            record.attention = Some(Attention::StaleRecovered);
        }
    });
    let id = entry.paths.id;
    db.set_workspace_commit(
        id,
        committed.change_id.as_str(),
        committed.commit_id.as_str(),
        None,
    )?;
    db.record_snapshot(id, committed.op_id.as_str(), now)?;
    if committed.divergent {
        db.set_workspace_attention(id, Some(Attention::Divergent), Some(true))?;
    } else if recovered {
        db.set_workspace_attention(id, Some(Attention::StaleRecovered), Some(false))?;
    }
    index::record(
        db,
        entry.record().repo_id,
        &SnapshotEntry {
            op_id: committed.op_id.clone(),
            workspace_id: id,
            commit_id: committed.commit_id.clone(),
            change_id: committed.change_id.clone(),
            kind,
            local: true,
            taken_at: Timestamp::from(committed.end_time),
        },
    )?;
    Ok(())
}

/// Why a snapshot walked, for its outcome (R2.23): for a Watchman
/// workspace, its journal's stale reason (jj narrows its scans); for a
/// notify one, nothing when it was narrowed, else the read's own reason,
/// the journal's, jj's, or else a full scan nobody asked the index for.
fn walk_reason(trigger: &Trigger, ran: &Ran) -> Option<WalkReason> {
    if !trigger.notify {
        return trigger.stale;
    }
    if ran.narrowed {
        return None;
    }
    let jj = ran.full_reason.and_then(|reason| match reason {
        FullScanReason::NotAsked => None,
        FullScanReason::NotNarrowable => Some(WalkReason::PathNotNarrowable),
        FullScanReason::Stale | FullScanReason::NoWorkingCopyCommit => {
            Some(WalkReason::StaleWorkingCopy)
        }
    });
    Some(
        trigger
            .walk
            .or(trigger.stale)
            .or(jj)
            .unwrap_or(WalkReason::CoveredByFullScan),
    )
}

/// The snapshot's log event: `info` when it wrote an operation, carried
/// edits onto a write's commit, or adopted a rewrite; `warn` when it
/// diverged, recovered, or carried with a conflict; `debug` otherwise.
/// `stale`: why the journal it took could not be trusted. `conflict`: the
/// carried commit has one.
fn log_outcome(
    outcome: &SnapshotOutcome,
    diverged: Option<Diverged>,
    repo: RepoId,
    (updated_files, conflict): (u32, bool),
    stale: Option<WalkReason>,
    begun: Instant,
) {
    let everything = stale.is_some();
    let walk_reason = outcome.walk_reason.map(WalkReason::as_str);
    let kind = outcome.kind.as_str();
    if outcome.carried && conflict {
        tracing::warn!(
            workspace_id = %outcome.workspace,
            %repo,
            commit_id = %outcome.commit_id,
            files_count = updated_files,
            conflict,
            "edits made during a write carried onto its commit, with a conflict"
        );
    } else if outcome.carried {
        tracing::info!(
            workspace_id = %outcome.workspace,
            %repo,
            commit_id = %outcome.commit_id,
            files_count = updated_files,
            conflict,
            "edits made during a write carried onto its commit"
        );
    }
    if let Some(diverged) = diverged {
        let cause = match diverged {
            Diverged::Edited => {
                "the workspace had edits of its own and did not follow a move of its commit"
            }
            Diverged::Clean => {
                "the workspace had no edits, but did not follow a move of its commit and kept its files"
            }
            Diverged::Unread => "the workspace did not follow a move of its commit",
        };
        tracing::warn!(
            workspace_id = %outcome.workspace,
            %repo,
            op_id = %outcome.op_id,
            commit_id = %outcome.commit_id,
            change_id = %outcome.change_id,
            "{cause}; the change is marked divergent"
        );
    } else if outcome.recovered {
        tracing::warn!(
            workspace_id = %outcome.workspace,
            %repo,
            op_id = %outcome.op_id,
            change_id = %outcome.change_id,
            "the workspace had no working-copy commit; recovered onto a new change"
        );
    } else if let Some(landed) = &outcome.started_on {
        tracing::info!(
            workspace_id = %outcome.workspace,
            %repo,
            op_id = %outcome.op_id,
            change_id = %outcome.change_id,
            commit_id = %landed,
            "the workspace's commit has landed; its edits went into a new change on it"
        );
    }
    if outcome.changed {
        tracing::info!(
            workspace_id = %outcome.workspace,
            %repo,
            op_id = %outcome.op_id,
            commit_id = %outcome.commit_id,
            elapsed_ms = elapsed_ms(begun),
            latency_ms = outcome.latency_ms,
            scan_ms = outcome.scan_ms,
            load_ms = outcome.load_ms,
            walk_ms = outcome.walk_ms,
            paths_count = outcome.paths_count,
            everything,
            narrowed = outcome.narrowed,
            walk_reason,
            "{kind} snapshot taken"
        );
    } else if outcome.adopted {
        tracing::info!(
            workspace_id = %outcome.workspace,
            %repo,
            commit_id = %outcome.commit_id,
            files_count = updated_files,
            elapsed_ms = elapsed_ms(begun),
            "working copy updated to its rewritten commit"
        );
    } else {
        tracing::debug!(
            workspace_id = %outcome.workspace,
            %repo,
            elapsed_ms = elapsed_ms(begun),
            paths_count = outcome.paths_count,
            everything,
            narrowed = outcome.narrowed,
            walk_reason,
            "{kind} snapshot found no changes"
        );
    }
}
