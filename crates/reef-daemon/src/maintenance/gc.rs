//! Garbage collection (R1.17): on request (`Maintenance.Gc`, `reef ws gc`)
//! and every `gc.interval` from the daemon's timer
//! ([`super::timer`], #95, ADR 0041).
//!
//! Nine steps per repository, in order, with creates of the repository
//! held off throughout (its create lock, exclusively):
//!
//! 1. **jj**: abandon the operations older than `keep_newer`, collect the
//!    operation store, rebuild the index, and run `git gc`
//!    ([`Manager::gc_jj`], which holds the repository's working copies
//!    still and moves them to the new head). A failure (`git` missing) is
//!    reported in [`GcReport::jj_error`] and the other steps still run.
//! 2. **Base cache**: entries no `active` or `releasing` workspace uses,
//!    least recently used first, down to `base_cache.max_entries`; one
//!    unused and last used before `keep_newer` goes regardless
//!    ([`crate::backend::BaseCache::evict`]).
//! 3. **Workspace rows**: `released` and `reclaimed` workspaces whose last
//!    reclaim is before `keep_newer`: their `wc/<id>` state directory, their
//!    leases, and the row. The `reclaims` log stays; `snapshots` rows are
//!    left to R1.16's reindex, which runs after GC.
//! 4. **Stores** (R1.20): sealed stores this repository built first that no
//!    loaded workspace mounts, that the `reef.toml` at no registered
//!    repository's default start revision (`main`, else the `default`
//!    workspace's change) names with its current lockfile, and that were
//!    built before `keep_newer`. If any repository's spec cannot be read,
//!    none are removed. Stores are shared by every repository, so the first
//!    report of a run also removes what no registered repository owns:
//!    unused stores a forgotten repository built, and `.failed-*` and
//!    `.replaced-*` directories from before `keep_newer`.
//!    Creates in every repository wait while stores are removed.
//! 5. **Symbols** (R2.14): the symbol index's entries and tree rows no
//!    workspace's working copy uses and none used since `keep_newer`, and
//!    then the least recently used down to `symbols.max_size`
//!    (`symbols/gc.rs`). A failure is logged and the run goes on:
//!    the index is a cache.
//! 6. **History** (R2.16): the history index's changes past
//!    `history.retention`, then the oldest down to `history.max_size`
//!    (`history/gc.rs`). Logged on failure, as step 5. Its follower waits
//!    from before step 1 until the operation ids step 1 rewrote are mapped
//!    in the index.
//! 7. **Evidence and artifacts** (R3.02, ADR 0056): evidence not on live
//!    work past `[evidence] retention`, then artifacts no evidence names (a
//!    day after their last use at the soonest, whatever `keep_newer` is),
//!    or only evidence that is not on live work past `[artifacts]
//!    retention`, then the least recently used down to `[artifacts]
//!    max_size`, then the store's leftovers
//!    ([`crate::artifacts::retention`]). A failure is logged and the run
//!    goes on, but is reported in [`GcReport::evidence_error`]: evidence and
//!    artifacts are authoritative, not a cache. Session keys are
//!    machine-wide, so the first report of a run then also sweeps the ones
//!    that ended over a week ago, and before `keep_newer`, that no evidence
//!    names, with their emptied sessions (R3.03,
//!    [`crate::identity::retention`]); a failure is logged.
//! 8. **Provenance** (R3.04, ADR 0058): records past `[provenance]
//!    compact_after` compacted to the first and last of each run under one
//!    context, records of changes with no visible commit past `[provenance]
//!    retention` deleted, and ended sessions with no record left
//!    ([`crate::provenance::retention`]). Before the session key sweep, so
//!    keys only the deleted records named go with it. A failure is logged
//!    and reported in [`GcReport::provenance_error`], as step 7's is.
//! 9. **Jobs** (R3.05, ADR 0059): executor jobs that finished before
//!    `[executor] job_retention` and `keep_newer`, with the record of the
//!    evidence they accepted; the evidence stays, under step 7's rules
//!    ([`crate::executor::retention`]). Open jobs are never touched. A
//!    failure is logged and reported in [`GcReport::jobs_error`], as step
//!    7's is.
//! 10. **Conflict assignments** (R3.27, ADR 0068): assignments closed more
//!     than 30 days ago (and before `keep_newer`), with their events
//!     ([`crate::assign::sweep`]), except a resolution awaiting a person's
//!     sign-off whose change is visible and not landed (R3.28). Open ones
//!     are never touched. Not in a dry run; a failure is logged.
//!
//! The first report of a run also removes the lease followers' logs,
//! `<state>/logs/follower-<workspace id>-<follower pid>.log`, whose
//! workspace is neither active nor releasing and whose follower has exited:
//! a running follower holds a lock on its log, which keeps the log of a
//! workspace this daemon does not know, such as one a follower started
//! through another daemon's socket renews. A failure is logged.
//!
//! `keep_newer` is `now - max(gc.undo_window, backup.retention while the
//! last backup is within it)` ([`keep_newer`]); every age cutoff uses it, so
//! nothing younger than the undo window, or than the last backup's
//! retention, is deleted. GC never touches a workspace directory or a base
//! an active workspace uses, and writes nothing of the user's jj workspaces
//! but the operation their working copy names (ADR 0040).
//!
//! A timed run ([`run_timed`]) does the same over every repository, going
//! on past one that fails where a requested run stops, and stops between
//! repositories at shutdown. A full run, timed or requested over every
//! repository and not a dry run, records its end in `meta.last_gc_at`,
//! which the timer counts its interval from. `base_bytes_unshared`
//! reports what eviction freed on disk with blocks cloned bases share
//! counted once, beside `base_bytes_freed`, which counts each in full.

use std::collections::HashSet;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reef_lib::error::{Classify, ErrorChain, ErrorKind};
use reef_lib::telemetry::elapsed_ms;

use crate::backend::BaseCacheError;
use crate::backend::base_cache::Evicted;
use crate::config::{BackupSection, GcSection};
use crate::daemon::AppState;
use crate::db::{Db, DbError, META_LAST_BACKUP_AT, META_LAST_GC_AT};
use crate::error::{Advice, Advise};
use crate::model::{RepoId, RepositoryRecord, Timestamp, WorkspaceState};
use crate::snapshot::index;
use crate::store::{FAILED, REPLACED, StoreKey};
use crate::workspace::{JjStep, Manager, measure};

/// What GC did to one repository; see `maintenance.proto`'s `GcReport`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GcReport {
    /// The repository.
    pub repo_id: RepoId,
    /// Nothing newer than this was deleted.
    pub keep_newer: Timestamp,
    /// The operation store and git objects, before the jj step.
    pub jj_bytes_before: u64,
    /// The same, after (equal in a dry run).
    pub jj_bytes_after: u64,
    /// Rebuilding jj's index.
    pub reindex_ms: u64,
    /// Why the jj step stopped short, if it did.
    pub jj_error: Option<String>,
    /// Base cache entries removed.
    pub base_entries_removed: u32,
    /// What they had allocated: an upper bound on what removing them freed.
    pub base_bytes_freed: u64,
    /// What removing them freed on disk, blocks they shared counted once
    /// (#95): `Some(0)` when none went, `None` unless every one was
    /// measured.
    pub base_bytes_unshared: Option<u64>,
    /// Ended workspace rows deleted.
    pub workspace_rows_removed: u32,
    /// What their `wc/<id>` state directories had allocated.
    pub wc_bytes_freed: u64,
    /// Stores removed (R1.20).
    pub stores_removed: u32,
    /// What they had allocated.
    pub store_bytes_freed: u64,
    /// The whole run for this repository.
    pub elapsed_ms: u64,
    /// Nothing was deleted; the counts are what would have gone.
    pub dry_run: bool,
    /// What step 7 did (R3.02); zero when it stopped short.
    pub retention: crate::artifacts::retention::Retention,
    /// Why step 7 stopped short, if it did.
    pub evidence_error: Option<String>,
    /// Session keys swept (R3.03): in the first report of a run only.
    pub session_keys_removed: u32,
    /// What step 8 did (R3.04); zero when it stopped short.
    pub provenance: crate::provenance::retention::Swept,
    /// Why step 8 stopped short, if it did.
    pub provenance_error: Option<String>,
    /// Jobs step 9 deleted, or would have (R3.05); zero when it stopped
    /// short.
    pub jobs_removed: u64,
    /// Why step 9 stopped short, if it did.
    pub jobs_error: Option<String>,
}

/// Failure of a GC run, other than the jj step's (which is reported).
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum GcRunError {
    /// The database failed.
    #[error(transparent)]
    Db(#[from] DbError),
    /// The base cache could not be evicted from.
    #[error("evict from the base cache")]
    BaseCache(#[from] BaseCacheError),
    /// A workspace's state directory could not be removed.
    #[error("remove {}", path.display())]
    RemoveStateDir {
        /// The directory.
        path: std::path::PathBuf,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
    /// A store directory could not be removed (R1.20).
    #[error("remove store {}", path.display())]
    RemoveStore {
        /// The directory.
        path: std::path::PathBuf,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
    /// A blocking task panicked.
    #[error("a GC task failed")]
    Task(#[from] tokio::task::JoinError),
}

/// Only the database's advice; nothing else here has a known fix.
impl Advise for GcRunError {
    fn advice(&self) -> Option<Advice> {
        match self {
            Self::Db(error) => error.advice(),
            _ => None,
        }
    }
}

impl Classify for GcRunError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::Db(error) => error.kind(),
            Self::BaseCache(error) => error.kind(),
            Self::RemoveStateDir { source, .. } | Self::RemoveStore { source, .. } => {
                reef_lib::error::classify_by_source(source)
            }
            Self::Task(_) => ErrorKind::Internal,
        }
    }
}

/// `now - max(undo_window, retention if last_backup_at + retention > now
/// else 0)`: the undo window, widened to the backup retention while the
/// last backup is within it (R1.18 writes `last_backup_at`).
pub fn keep_newer(
    gc: &GcSection,
    backup: &BackupSection,
    last_backup_at: Option<SystemTime>,
    now: SystemTime,
) -> SystemTime {
    let backup_recent = last_backup_at.is_some_and(|at| at + backup.retention > now);
    let window = if backup_recent {
        gc.undo_window.max(backup.retention)
    } else {
        gc.undo_window
    };
    // Not before the epoch, which jj's `git gc` call cannot express.
    now.checked_sub(window)
        .unwrap_or(UNIX_EPOCH)
        .max(UNIX_EPOCH)
}

/// `meta.last_backup_at`, if a backup was ever taken. A value that does not
/// parse is ignored with a warning.
fn last_backup_at(state: &AppState) -> Result<Option<SystemTime>, DbError> {
    meta_time(state, META_LAST_BACKUP_AT)
}

/// `meta.last_gc_at`, if a full run ever ended (#95). A value that does not
/// parse is ignored with a warning.
pub fn last_gc_at(state: &AppState) -> Result<Option<SystemTime>, DbError> {
    meta_time(state, META_LAST_GC_AT)
}

fn meta_time(state: &AppState, key: &str) -> Result<Option<SystemTime>, DbError> {
    let Some(text) = state.db.meta(key)? else {
        return Ok(None);
    };
    if let Ok(millis) = text.parse::<u64>() {
        Ok(Some(UNIX_EPOCH + Duration::from_millis(millis)))
    } else {
        tracing::warn!(key, value = %text, "meta value is not unix milliseconds; ignored");
        Ok(None)
    }
}

/// Records now as the end of a full run. A failure is logged: the timer
/// then runs again at the next start.
fn record_full_run(state: &AppState) {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis());
    if let Err(error) = state.db.set_meta(META_LAST_GC_AT, &millis.to_string()) {
        tracing::warn!(
            error = %ErrorChain(&error),
            "cannot record when GC ran; the next start runs it again"
        );
    }
}

/// What started a run, recorded in its span.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    /// `Maintenance.CollectGarbage`.
    Request,
    /// The daemon's timer.
    Timer,
}

impl Trigger {
    fn as_str(self) -> &'static str {
        match self {
            Trigger::Request => "request",
            Trigger::Timer => "timer",
        }
    }
}

/// Runs GC on `repo`, or on every registered repository, in registration
/// order, stopping at the first that fails. Holds nothing but each
/// repository's create lock; the caller holds the maintenance lock. A run
/// over every repository that is not a dry run records its end in
/// `meta.last_gc_at`.
pub async fn run(
    state: &AppState,
    repo: Option<RepoId>,
    dry_run: bool,
) -> Result<Vec<GcReport>, GcRunError> {
    let records = match repo {
        Some(id) => vec![state.db.repository(id)?],
        None => state.db.repositories()?,
    };
    let last_backup = last_backup_at(state)?;
    let mut reports = Vec::with_capacity(records.len());
    for (index, record) in records.iter().enumerate() {
        let leftovers = index == 0;
        reports.push(
            run_repo(
                state,
                record,
                last_backup,
                dry_run,
                leftovers,
                Trigger::Request,
            )
            .await?,
        );
    }
    if repo.is_none() && !dry_run {
        record_full_run(state);
    }
    Ok(reports)
}

/// What a timed run did.
#[derive(Debug, Default)]
pub struct TimedRun {
    /// One per repository that finished.
    pub reports: Vec<GcReport>,
    /// The repositories that failed.
    pub failed: Vec<RepoId>,
    /// Repositories left for shutdown.
    pub skipped: usize,
}

/// The timer's run (#95): every registered repository in registration
/// order, logging a repository that fails and going on to the next. Stops
/// between repositories once shutdown begins, without recording the run.
/// Otherwise records its end in `meta.last_gc_at`, failures included. The
/// caller holds the maintenance lock.
pub async fn run_timed(state: &AppState) -> TimedRun {
    let begun = Instant::now();
    let mut run = TimedRun::default();
    let listed = state
        .db
        .repositories()
        .and_then(|records| Ok((records, last_backup_at(state)?)));
    let (records, last_backup) = match listed {
        Ok(listed) => listed,
        Err(error) => {
            tracing::error!(error = %ErrorChain(&error), "timed GC cannot read the repositories; it retries at the next interval");
            return run;
        }
    };
    if records.is_empty() {
        tracing::debug!("timed GC: no repositories");
        record_full_run(state);
        return run;
    }
    tracing::info!(repo_count = records.len(), "timed GC started");
    // The stores no repository owns go with the first report that gets
    // through: a first repository that keeps failing must not keep them.
    let mut leftovers = true;
    for (index, record) in records.iter().enumerate() {
        if state.shutdown.is_cancelled() {
            run.skipped = records.len() - index;
            tracing::info!(skipped_count = run.skipped, "timed GC stopped for shutdown");
            return run;
        }
        match run_repo(state, record, last_backup, false, leftovers, Trigger::Timer).await {
            Ok(report) => {
                leftovers = false;
                run.reports.push(report);
            }
            Err(error) => {
                tracing::error!(
                    repo = %record.id,
                    error = %ErrorChain(&error),
                    "timed GC failed for this repository; the next run retries"
                );
                run.failed.push(record.id);
            }
        }
    }
    record_full_run(state);
    tracing::info!(
        repo_count = records.len(),
        failed_count = run.failed.len(),
        elapsed_ms = elapsed_ms(begun),
        "timed GC finished"
    );
    run
}

#[tracing::instrument(skip_all, fields(repo = %record.id, dry_run = dry_run, trigger = trigger.as_str()))]
#[expect(clippy::too_many_lines, reason = "the seven steps, in their order")]
async fn run_repo(
    state: &AppState,
    record: &RepositoryRecord,
    last_backup: Option<SystemTime>,
    dry_run: bool,
    store_leftovers: bool,
    trigger: Trigger,
) -> Result<GcReport, GcRunError> {
    let begun = Instant::now();
    let id = record.id;
    let config = &state.config;
    let keep_newer = keep_newer(
        &config.file.gc,
        &config.file.backup,
        last_backup,
        SystemTime::now(),
    );
    let manager: &Manager = &state.manager;
    let create_lock = manager.repo_lock(id);
    let _no_creates = create_lock.write().await;

    // 1. The history index's follower waits until the ids the jj step
    // rewrites are mapped (R2.16).
    let paused = if dry_run {
        None
    } else {
        state.history.pause(id).await
    };
    let handle = state.repos.get(id);
    let jj = match &handle {
        None => JjStep {
            error: Some(format!("repository {id} is not open")),
            ..JjStep::default()
        },
        Some(handle) if dry_run => {
            let bytes = match handle.call(|head| head.repo.gc_measured_dirs()).await {
                Ok(dirs) => measure(&dirs).await,
                Err(_) => 0,
            };
            JjStep {
                bytes_before: bytes,
                bytes_after: bytes,
                ..JjStep::default()
            }
        }
        Some(handle) => {
            let jj = manager.gc_jj(id, handle, keep_newer).await;
            state.reads.clear(id);
            jj
        }
    };
    match (&jj.error, trigger) {
        (None, _) => {}
        (Some(error), Trigger::Request) => {
            tracing::error!(error = %error, "the jj step of GC stopped short");
        }
        // Unattended, a busy checkout or a workspace that would not settle
        // is expected now and then.
        (Some(error), Trigger::Timer) => tracing::warn!(
            error = %error,
            "the jj step of timed GC stopped short; the next run retries"
        ),
    }

    if paused.is_some() && !jj.rewritten.is_empty() {
        let (history, rewritten) = (Arc::clone(&state.history), jj.rewritten.clone());
        let mapped = tokio::task::spawn_blocking(move || history.rewrite(id, &rewritten)).await;
        match mapped {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(
                error = %ErrorChain(&error),
                "mapping the history index's operation ids failed; it catches up"
            ),
            Err(error) => {
                tracing::warn!(error = %error, "mapping the history index's operation ids panicked");
            }
        }
    }
    drop(paused);
    // The lifecycle transitions' operation ids follow the rewrite (R3.09);
    // still under the create lock, so no transition records meanwhile.
    if !jj.rewritten.is_empty() {
        crate::lifecycle::map_operations(state, id, &jj.rewritten);
        // And the undo records' (R3.26).
        crate::undo::records::map_operations(state, id, &jj.rewritten);
        // And the comments' (R3.12).
        crate::comments::map_operations(state, id, &jj.rewritten);
    }

    let rest = clean_up(state, id, keep_newer, dry_run, store_leftovers).await;

    // 5.
    if let Err(error) = crate::symbols::gc::run(state, id, keep_newer, dry_run).await {
        tracing::warn!(error = %ErrorChain(&error), "the symbols step of GC failed");
    }

    // 6.
    let history = Arc::clone(&state.history);
    match tokio::task::spawn_blocking(move || history.gc(id, dry_run)).await {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => {
            tracing::warn!(error = %ErrorChain(&error), "the history step of GC failed");
        }
        Err(error) => tracing::warn!(error = %error, "the history step of GC panicked"),
    }

    // 7.
    let (retention, evidence_error) = match crate::artifacts::retention::run(
        state, id, keep_newer, dry_run,
    )
    .await
    {
        Ok(retention) => (retention, None),
        Err(error) => {
            let text = ErrorChain(&error).to_string();
            match trigger {
                Trigger::Request => tracing::error!(
                    error = %text,
                    "the evidence and artifacts step of GC stopped short"
                ),
                Trigger::Timer => tracing::warn!(
                    error = %text,
                    "the evidence and artifacts step of timed GC stopped short; the next run retries"
                ),
            }
            (
                crate::artifacts::retention::Retention::default(),
                Some(text),
            )
        }
    };
    // Pruned evidence and artifacts change what policy sees, outside the
    // automatic service's keys (R3.45).
    if !dry_run && (retention.evidence_removed > 0 || retention.artifacts_collected > 0) {
        state.automatic.mark_all(id);
    }

    // 8.
    let (provenance, provenance_error) =
        match crate::provenance::retention::run(state, id, keep_newer, dry_run).await {
            Ok(swept) => (swept, None),
            Err(error) => {
                let text = ErrorChain(&error).to_string();
                match trigger {
                    Trigger::Request => {
                        tracing::error!(error = %text, "the provenance step of GC stopped short");
                    }
                    Trigger::Timer => tracing::warn!(
                        error = %text,
                        "the provenance step of timed GC stopped short; the next run retries"
                    ),
                }
                (crate::provenance::retention::Swept::default(), Some(text))
            }
        };

    // 10. (after 9, below)
    let sweep_assignments = || async {
        Ok::<_, std::convert::Infallible>(
            crate::assign::sweep(state, id, Timestamp::from(keep_newer)).await,
        )
    };

    // 9.
    let (jobs_removed, jobs_error) = {
        let db = Arc::clone(&state.db);
        let retention = state.config.file.executor.job_retention;
        let now = state.executor.now();
        let keep = Timestamp::from(keep_newer);
        let swept = tokio::task::spawn_blocking(move || {
            crate::executor::retention::sweep(&db, id, now, retention, keep, dry_run)
        })
        .await;
        let failed = match swept {
            Ok(Ok(swept)) => Ok(swept.removed),
            Ok(Err(error)) => Err(ErrorChain(&error).to_string()),
            Err(error) => Err(error.to_string()),
        };
        match failed {
            Ok(removed) => (removed, None),
            Err(text) => {
                match trigger {
                    Trigger::Request => {
                        tracing::error!(error = %text, "the jobs step of GC stopped short");
                    }
                    Trigger::Timer => tracing::warn!(
                        error = %text,
                        "the jobs step of timed GC stopped short; the next run retries"
                    ),
                }
                (0, Some(text))
            }
        }
    };
    if !dry_run {
        match sweep_assignments().await {
            Ok(Ok(0)) => {}
            Ok(Ok(removed)) => {
                tracing::info!(removed, "closed conflict assignments deleted");
            }
            Ok(Err(error)) => {
                tracing::warn!(error = %ErrorChain(&error), "the conflict assignment step of GC stopped short");
            }
            Err(error) => {
                tracing::warn!(error = %error, "the conflict assignment step of GC stopped short");
            }
        }
        // The undo records' closed marks and orphaned records (R3.26).
        match crate::undo::records::gc(state, id, Timestamp::from(keep_newer)).await {
            Ok((rows, records)) if rows + records > 0 => {
                tracing::info!(rows, records, "closed undo marks deleted");
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(error = %ErrorChain(&error), "the undo record step of GC stopped short");
            }
        }
    }

    // Session keys are machine-wide: the first report sweeps them, after
    // steps 7 and 8 have deleted the evidence and provenance that named
    // them (R3.03).
    let session_keys_removed = if store_leftovers {
        let db = Arc::clone(&state.db);
        match tokio::task::spawn_blocking(move || {
            crate::identity::retention::sweep(&db, keep_newer, dry_run)
        })
        .await
        {
            Ok(Ok(swept)) => swept.keys,
            Ok(Err(error)) => {
                tracing::warn!(error = %ErrorChain(&error), "the session key sweep of GC failed");
                0
            }
            Err(error) => {
                tracing::warn!(error = %error, "the session key sweep of GC panicked");
                0
            }
        }
    } else {
        0
    };

    let follower_logs_removed = if store_leftovers {
        let db = Arc::clone(&state.db);
        let logs = config.paths.logs.clone();
        match tokio::task::spawn_blocking(move || {
            remove_ended_logs(&db, follower_logs(&logs)?, dry_run)
        })
        .await
        {
            Ok(Ok(removed)) => removed,
            Ok(Err(error)) => {
                tracing::warn!(error = %ErrorChain(&error), "the follower log sweep of GC failed");
                0
            }
            Err(error) => {
                tracing::warn!(error = %error, "the follower log sweep of GC panicked");
                0
            }
        }
    } else {
        0
    };

    // Whatever steps 2 to 5 came to: the jj step has rewritten the
    // operation ids the index names.
    if !dry_run && let Some(handle) = &handle {
        reindex(state, handle, id).await;
    }
    let (evicted, (workspace_rows_removed, wc_bytes_freed), (stores_removed, store_bytes_freed)) =
        rest?;
    let report = GcReport {
        repo_id: id,
        keep_newer: Timestamp::from(keep_newer),
        jj_bytes_before: jj.bytes_before,
        jj_bytes_after: jj.bytes_after,
        reindex_ms: jj.reindex_ms,
        jj_error: jj.error,
        base_entries_removed: u32::try_from(evicted.len()).unwrap_or(u32::MAX),
        base_bytes_freed: evicted.iter().map(|entry| entry.bytes).sum(),
        base_bytes_unshared: evicted.iter().map(|entry| entry.unshared_bytes).sum(),
        workspace_rows_removed,
        wc_bytes_freed,
        stores_removed,
        store_bytes_freed,
        elapsed_ms: elapsed_ms(begun),
        dry_run,
        retention,
        evidence_error,
        session_keys_removed,
        provenance,
        provenance_error,
        jobs_removed,
        jobs_error,
    };
    tracing::info!(
        keep_newer = %report.keep_newer,
        abandoned_count = jj.operations_abandoned,
        jj_bytes_before = report.jj_bytes_before,
        jj_bytes_after = report.jj_bytes_after,
        reindex_ms = report.reindex_ms,
        base_entries_removed = report.base_entries_removed,
        base_bytes_freed = report.base_bytes_freed,
        base_bytes_unshared = report.base_bytes_unshared,
        workspace_rows_removed = report.workspace_rows_removed,
        wc_bytes_freed = report.wc_bytes_freed,
        stores_removed = report.stores_removed,
        store_bytes_freed = report.store_bytes_freed,
        evidence_removed_count = report.retention.evidence_removed,
        artifacts_collected_count = report.retention.artifacts_collected,
        artifact_freed_bytes = report.retention.artifact_bytes_freed,
        session_keys_removed_count = report.session_keys_removed,
        provenance_compacted_count = report.provenance.compacted,
        provenance_removed_count = report.provenance.removed,
        jobs_removed_count = report.jobs_removed,
        follower_logs_removed_count = follower_logs_removed,
        elapsed_ms = report.elapsed_ms,
        "garbage collection finished"
    );
    Ok(report)
}

/// Steps 2 to 4 of [`run_repo`]: what was evicted, and the rows and the
/// stores removed with their bytes.
async fn clean_up(
    state: &AppState,
    id: RepoId,
    keep_newer: SystemTime,
    dry_run: bool,
    store_leftovers: bool,
) -> Result<(Vec<Evicted>, (u32, u64), (u32, u64)), GcRunError> {
    // 2.
    let keep: HashSet<String> = state
        .db
        .workspaces(
            Some(id),
            &[WorkspaceState::Active, WorkspaceState::Releasing],
        )?
        .into_iter()
        .map(|ws| ws.base_tree_id)
        .collect();
    let cache = state.manager.base_cache(id);
    let max_entries = state.config.file.base_cache.max_entries;
    let evicted =
        tokio::task::spawn_blocking(move || cache.evict(&keep, max_entries, keep_newer, dry_run))
            .await??;

    // 3.
    let rows = remove_ended_rows(state, id, keep_newer, dry_run).await?;

    // 4.
    let stores = remove_stores(state, id, keep_newer, dry_run, store_leftovers).await?;
    Ok((evicted, rows, stores))
}

/// Step 3: deletes the rows of workspaces that ended before `keep_newer`,
/// with their leases and state directories. Returns the rows removed and
/// the bytes their state directories had allocated.
async fn remove_ended_rows(
    state: &AppState,
    id: RepoId,
    keep_newer: SystemTime,
    dry_run: bool,
) -> Result<(u32, u64), GcRunError> {
    let wc_root = state.config.paths.repo_dir(id).join("wc");
    let mut removed = 0u32;
    let mut bytes = 0;
    for row in state
        .db
        .ended_workspaces_before(id, Timestamp::from(keep_newer))?
    {
        // Only a state directory where the daemon puts them; anything else
        // the row names is left alone.
        if row.state_dir.starts_with(&wc_root) {
            bytes += measure(std::slice::from_ref(&row.state_dir)).await;
            if !dry_run {
                remove_dir(&row.state_dir).await?;
            }
        } else {
            tracing::warn!(
                workspace_id = %row.id,
                path = %row.state_dir.display(),
                "state directory is outside the daemon's; not removed"
            );
        }
        if !dry_run {
            state.db.delete_ended_workspace(row.id)?;
        }
        removed += 1;
    }
    Ok((removed, bytes))
}

/// The lease followers' logs in `logs`, by workspace id.
fn follower_logs(logs: &Path) -> io::Result<Vec<(String, std::path::PathBuf)>> {
    let entries = match std::fs::read_dir(logs) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry?;
        if let Some(id) = entry
            .file_name()
            .to_str()
            .and_then(reef_client::paths::follower_log_workspace)
        {
            found.push((id.to_owned(), entry.path()));
        }
    }
    Ok(found)
}

/// Removes the logs in `found` whose workspace is neither active nor
/// releasing and that no running follower holds, or would in a dry run,
/// and returns how many. `found` is listed before the workspaces are read,
/// since a log is written only after its workspace exists.
fn remove_ended_logs(
    db: &Db,
    found: Vec<(String, std::path::PathBuf)>,
    dry_run: bool,
) -> io::Result<u32> {
    let live: HashSet<String> = db
        .workspaces(None, &[WorkspaceState::Active, WorkspaceState::Releasing])
        .map_err(io::Error::other)?
        .iter()
        .map(|ws| ws.id.as_hex())
        .collect();
    let mut removed = 0;
    for (id, path) in found {
        if live.contains(&id) {
            continue;
        }
        match held(&path) {
            Ok(true) => continue,
            Ok(false) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %ErrorChain(&error),
                    "cannot tell whether a follower holds this log; kept"
                );
                continue;
            }
        }
        if !dry_run {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            }
        }
        removed += 1;
    }
    Ok(removed)
}

/// Whether a running follower holds `log`: its log is locked from before
/// it starts until it exits. A follower's log is a regular file, so
/// anything else is not held and is not opened, since opening a FIFO
/// blocks.
fn held(log: &Path) -> io::Result<bool> {
    if !std::fs::symlink_metadata(log)?.is_file() {
        return Ok(false);
    }
    match std::fs::File::open(log)?.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(std::fs::TryLockError::WouldBlock) => Ok(true),
        Err(std::fs::TryLockError::Error(error)) => Err(error),
    }
}

/// Step 4: removes the stores `id` built first that nothing keeps, and with
/// `leftovers` the failed and replaced build directories older than
/// `keep_newer`. Returns how many went and the bytes they had allocated.
async fn remove_stores(
    state: &AppState,
    id: RepoId,
    keep_newer: SystemTime,
    dry_run: bool,
    leftovers: bool,
) -> Result<(u32, u64), GcRunError> {
    let manager: &Manager = &state.manager;
    let stores = manager.stores();
    // Read before the lock, which holds every create off.
    let mut keep: HashSet<StoreKey> = HashSet::new();
    for repo in state.db.repositories()? {
        let Some(handle) = state.repos.get(repo.id) else {
            tracing::warn!(other_repo = %repo.id, "repository is not open; keeping every store");
            return Ok((0, 0));
        };
        match manager.default_store_keys(&handle).await {
            Ok(keys) => keep.extend(keys),
            Err(error) => {
                tracing::warn!(other_repo = %repo.id, error = %ErrorChain(&error), "cannot read the repository's stores; keeping every store");
                return Ok((0, 0));
            }
        }
    }
    let _no_mounts = stores.mounting.write().await;
    keep.extend(manager.stores_in_use().into_keys());
    let cutoff = Timestamp::from(keep_newer);
    let registered: HashSet<RepoId> = state
        .db
        .repositories()?
        .into_iter()
        .map(|repo| repo.id)
        .collect();
    let mut removed = 0u32;
    let mut bytes = 0;
    for row in state.db.stores()? {
        let key = StoreKey {
            name: row.name.clone(),
            lockfile_hash: row.lockfile_hash.clone(),
        };
        let old = row.built_at.is_some_and(|at| at < cutoff);
        // A store whose first builder was forgotten is the first report's.
        let ours = row.repo_id == id || (leftovers && !registered.contains(&row.repo_id));
        if !ours || !row.sealed || !old || keep.contains(&key) || stores.is_building(&key) {
            continue;
        }
        // The whole store directory: `row.path` is its contents, one level
        // down (or, for a store sealed before that layout, the directory).
        let dir = stores.dir(&key);
        bytes += measure(std::slice::from_ref(&dir)).await;
        if !dry_run {
            state.db.delete_store(&key.name, &key.lockfile_hash)?;
            remove_store_dir(&dir).await?;
        }
        tracing::info!(store = %key.name, lockfile_hash = %key.lockfile_hash, "unused store removed");
        removed += 1;
    }
    if leftovers {
        let cutoff_ms = keep_newer
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_millis());
        for (_, file, path) in stores.leftovers() {
            let stamp = file
                .split_once(&format!(".{FAILED}"))
                .or_else(|| file.split_once(&format!(".{REPLACED}")))
                .and_then(|(_, millis)| millis.parse::<u128>().ok());
            if stamp.is_none_or(|millis| millis >= cutoff_ms) {
                continue;
            }
            bytes += measure(std::slice::from_ref(&path)).await;
            if !dry_run {
                remove_store_dir(&path).await?;
            }
            removed += 1;
        }
    }
    Ok((removed, bytes))
}

/// Removes a store directory, whose sealed files and directories are
/// read-only, tolerating one already gone.
async fn remove_store_dir(dir: &Path) -> Result<(), GcRunError> {
    match crate::backend::fs_util::remove_tree_async(dir).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(GcRunError::RemoveStore {
            path: dir.to_owned(),
            source,
        }),
    }
}

/// Removes a state directory, tolerating one already gone.
async fn remove_dir(dir: &Path) -> Result<(), GcRunError> {
    let path = dir.to_owned();
    let removed = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&path)).await?;
    match removed {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(GcRunError::RemoveStateDir {
            path: dir.to_owned(),
            source,
        }),
    }
}

/// R1.16's reindex after the jj step rewrote the operation ids its rows
/// name. A failure is logged; the next daemon start reindexes again. Runs
/// inside [`run_repo`]'s span, which carries the repository.
async fn reindex(state: &AppState, handle: &crate::repo::RepoHandle, id: RepoId) {
    let limit = usize::try_from(state.config.file.gc.reindex_limit).unwrap_or(usize::MAX);
    match index::reindex(&state.db, handle, id, limit).await {
        Ok(report) => tracing::info!(
            added_count = report.added,
            removed_count = report.removed,
            truncated = report.truncated,
            "snapshot index reconciled after GC"
        ),
        Err(error) => tracing::error!(
            error = %ErrorChain(&error),
            "cannot reconcile the snapshot index after GC"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: Duration = Duration::from_hours(24);

    fn sections(undo: Duration, retention: Duration) -> (GcSection, BackupSection) {
        let gc = GcSection {
            undo_window: undo,
            ..GcSection::default()
        };
        let backup = BackupSection {
            retention,
            ..BackupSection::default()
        };
        (gc, backup)
    }

    #[test]
    fn keep_newer_is_the_undo_window_without_a_recent_backup() {
        let now = UNIX_EPOCH + 100 * DAY;
        let (gc, backup) = sections(7 * DAY, 30 * DAY);
        assert_eq!(keep_newer(&gc, &backup, None, now), now - 7 * DAY);
        let long_ago = Some(now - 31 * DAY);
        assert_eq!(keep_newer(&gc, &backup, long_ago, now), now - 7 * DAY);
    }

    #[test]
    fn a_recent_backup_widens_it_to_the_retention() {
        let now = UNIX_EPOCH + 100 * DAY;
        let (gc, backup) = sections(7 * DAY, 30 * DAY);
        let yesterday = Some(now - DAY);
        assert_eq!(keep_newer(&gc, &backup, yesterday, now), now - 30 * DAY);
        // A retention shorter than the undo window never narrows it.
        let (gc, backup) = sections(7 * DAY, DAY / 2);
        let hour_ago = Some(now - Duration::from_hours(1));
        assert_eq!(keep_newer(&gc, &backup, hour_ago, now), now - 7 * DAY);
    }

    /// A follower writes only regular files, so GC opens nothing else: a
    /// FIFO would block the open, and a dangling symlink would fail it.
    /// Neither is held, so its workspace alone decides.
    #[test]
    fn held_opens_only_regular_files() {
        let logs = tempfile::tempdir().unwrap();
        let fifo = logs.path().join("follower-ab-1.log");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let dangling = logs.path().join("follower-ab-2.log");
        std::os::unix::fs::symlink(logs.path().join("gone"), &dangling).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            tx.send((held(&fifo).ok(), held(&dangling).ok())).unwrap();
        });
        let found = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("held blocked on a FIFO");
        assert_eq!(found, (Some(false), Some(false)));
    }

    #[test]
    fn zero_window_is_now_and_huge_windows_saturate() {
        let now = UNIX_EPOCH + DAY;
        let (gc, backup) = sections(Duration::ZERO, 30 * DAY);
        assert_eq!(keep_newer(&gc, &backup, None, now), now);
        let (gc, backup) = sections(1000 * DAY, 30 * DAY);
        assert_eq!(keep_newer(&gc, &backup, None, now), UNIX_EPOCH);
    }
}
