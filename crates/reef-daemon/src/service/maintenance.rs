//! `reef.api.v1.MaintenanceService`: garbage collection (R1.17), backup and
//! quiesce (R1.18), the migration check (R4.03) and the export to git (R4.16).

use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures::Stream;
use reef_api::v1::export_repository_response::Event as ExportEvent;
use reef_api::v1::maintenance_service_server::MaintenanceService;
use reef_api::v1::migrate_repository_response::Event as MigrateEvent;
use reef_api::v1::{
    self, BackupRequest, BackupResponse, BackupStep, CollectGarbageRequest, CollectGarbageResponse,
    ExportRepositoryRequest, ExportRepositoryResponse, MigrateRepositoryRequest,
    MigrateRepositoryResponse, QuiesceRequest, QuiesceResponse, ResumeRequest, ResumeResponse,
};
use reef_lib::jj::BackendKind;
use reef_lib::jj::git_export::ExportDirError;
use reef_lib::jj::migrate::{MigrateError, Progress, Step};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status};
use tracing::Instrument as _;

use super::convert::{request_duration, timestamp};
use crate::daemon::AppState;
use crate::error::{check_only, status};
use crate::maintenance::gc::{self, GcReport};
use crate::maintenance::{Task, backup, export, migrate, quiesce};
use crate::model::RepoId;

/// Progress messages buffered for a slow client; more are dropped.
const PROGRESS_BUFFER: usize = 64;

type BackupStream = Pin<Box<dyn Stream<Item = Result<BackupResponse, Status>> + Send>>;
type ExportStream = Pin<Box<dyn Stream<Item = Result<ExportRepositoryResponse, Status>> + Send>>;
type MigrateStream = Pin<Box<dyn Stream<Item = Result<MigrateRepositoryResponse, Status>> + Send>>;

/// Serves `MaintenanceService`.
#[derive(Debug)]
pub struct MaintenanceHandler {
    state: Arc<AppState>,
}

impl MaintenanceHandler {
    /// A service over `state`.
    pub fn new(state: Arc<AppState>) -> MaintenanceHandler {
        MaintenanceHandler { state }
    }
}

impl From<&GcReport> for v1::GcReport {
    fn from(report: &GcReport) -> Self {
        Self {
            repo_id: report.repo_id.as_hex(),
            keep_newer: Some(timestamp(report.keep_newer)),
            jj_bytes_before: report.jj_bytes_before,
            jj_bytes_after: report.jj_bytes_after,
            reindex_ms: report.reindex_ms,
            jj_error: report.jj_error.clone().unwrap_or_default(),
            base_entries_removed: report.base_entries_removed,
            base_bytes_freed: report.base_bytes_freed,
            workspace_rows_removed: report.workspace_rows_removed,
            wc_bytes_freed: report.wc_bytes_freed,
            stores_removed: report.stores_removed,
            store_bytes_freed: report.store_bytes_freed,
            elapsed_ms: report.elapsed_ms,
            dry_run: report.dry_run,
            base_bytes_unshared: report.base_bytes_unshared,
            evidence_removed: report.retention.evidence_removed,
            artifacts_collected: report.retention.artifacts_collected,
            artifact_bytes_freed: report.retention.artifact_bytes_freed,
            artifact_bytes: report.retention.artifact_bytes,
            evidence_error: report.evidence_error.clone().unwrap_or_default(),
            session_keys_removed: report.session_keys_removed,
            provenance_compacted: u32::try_from(report.provenance.compacted).unwrap_or(u32::MAX),
            provenance_removed: u32::try_from(report.provenance.removed).unwrap_or(u32::MAX),
            provenance_error: report.provenance_error.clone().unwrap_or_default(),
            jobs_removed: u32::try_from(report.jobs_removed).unwrap_or(u32::MAX),
            jobs_error: report.jobs_error.clone().unwrap_or_default(),
        }
    }
}

impl MaintenanceHandler {
    /// A request's `repo`: `None` when empty, else resolved.
    fn repo(&self, text: &str) -> Result<Option<RepoId>, Status> {
        if text.trim().is_empty() {
            return Ok(None);
        }
        Ok(Some(
            self.state.manager.resolve_repo(text).map_err(status)?.id,
        ))
    }
}

/// A step of a check as the API reports it.
fn progress_event(progress: Progress) -> MigrateRepositoryResponse {
    let step = match progress.step {
        Step::Objects => v1::MigrateStep::Objects,
        Step::Operations => v1::MigrateStep::Operations,
        Step::ReadBack => v1::MigrateStep::ReadBack,
    };
    MigrateRepositoryResponse {
        event: Some(MigrateEvent::Progress(v1::MigrateProgress {
            step: step.into(),
            done: u64::try_from(progress.done).unwrap_or(u64::MAX),
            total: u64::try_from(progress.total).unwrap_or(u64::MAX),
        })),
    }
}

#[tonic::async_trait]
impl MaintenanceService for MaintenanceHandler {
    type BackupStream = BackupStream;
    type MigrateRepositoryStream = MigrateStream;
    type ExportRepositoryStream = ExportStream;

    #[tracing::instrument(skip_all, fields(repo = %request.get_ref().repo))]
    async fn export_repository(
        &self,
        request: Request<ExportRepositoryRequest>,
    ) -> Result<Response<Self::ExportRepositoryStream>, Status> {
        let request = request.into_inner();
        let state = Arc::clone(&self.state);
        let repo = state.manager.resolve_repo(&request.repo).map_err(status)?;
        let handle = state.manager.handle(repo.id).map_err(status)?;
        if handle.backend_kind() == BackendKind::Git {
            return Err(status(export::already_git(&state, &repo, &handle).await));
        }
        let input = export::ExportInput::new(repo, request).map_err(status)?;
        let maintenance = state
            .maintenance
            .try_acquire(Task::Export)
            .map_err(status)?;
        let (events, stream) = mpsc::channel(PROGRESS_BUFFER);
        let cancel = Arc::new(AtomicBool::new(false));
        // Its own task: the run ends, and removes what it made, whether or
        // not anyone waits for it.
        crate::old_ids::spawn(
            async move {
                let _maintenance = maintenance;
                let progress = {
                    let events = events.clone();
                    // A client with no room misses a step; the result is
                    // sent with `send`, waiting for room.
                    move |progress| {
                        let _ = events.try_send(Ok(export::progress_event(progress)));
                        #[cfg(feature = "testing")]
                        crate::testing::export_step(progress);
                    }
                };
                let run = export::run(&state, &handle, input, Arc::clone(&cancel), progress);
                tokio::pin!(run);
                let finished = tokio::select! {
                    finished = &mut run => finished,
                    // The client went away, or the daemon is stopping: the
                    // export stops at its next object and removes its
                    // directory.
                    () = async {
                        tokio::select! {
                            () = events.closed() => {}
                            () = state.shutdown.cancelled() => {}
                        }
                    } => {
                        tracing::info!("cancelling the export");
                        cancel.store(true, Ordering::Relaxed);
                        #[cfg(feature = "testing")]
                        crate::testing::export_cancelling();
                        run.await
                    }
                };
                match finished {
                    Ok((summary, listings)) => {
                        let messages = listings
                            .into_iter()
                            .map(ExportEvent::Listing)
                            .chain([ExportEvent::Export(summary)]);
                        for event in messages {
                            let message = ExportRepositoryResponse { event: Some(event) };
                            if events.send(Ok(message)).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(error) => {
                        // Nobody cancelled what a shutdown stopped, and it
                        // may be run again.
                        let stopped = matches!(
                            error,
                            export::ExportRepositoryError::Export(ExportDirError::Cancelled)
                        ) && state.shutdown.is_cancelled();
                        let error = if stopped {
                            export::ExportRepositoryError::Stopping
                        } else {
                            error
                        };
                        let _ = events.send(Err(status(error))).await;
                    }
                }
            }
            .instrument(tracing::Span::current()),
        );
        Ok(Response::new(Box::pin(ReceiverStream::new(stream))))
    }

    #[tracing::instrument(skip_all, fields(repo = %request.get_ref().repo))]
    async fn migrate_repository(
        &self,
        request: Request<MigrateRepositoryRequest>,
    ) -> Result<Response<Self::MigrateRepositoryStream>, Status> {
        let request = request.into_inner();
        if request.action() != v1::MigrateAction::Check {
            return Err(check_only());
        }
        let state = Arc::clone(&self.state);
        let repo = state.manager.resolve_repo(&request.repo).map_err(status)?;
        let handle = state
            .repos
            .get(repo.id)
            .ok_or_else(|| status(quiesce::QuiesceError::RepoNotOpen(repo.id)))?;
        let settings = handle
            .call(|head| head.settings.clone())
            .await
            .map_err(status)?;
        let maintenance = state
            .maintenance
            .try_acquire(Task::MigrateCheck)
            .map_err(status)?;
        let (events, stream) = mpsc::channel(PROGRESS_BUFFER);
        let cancel = Arc::new(AtomicBool::new(false));
        let job = tokio::task::spawn_blocking({
            let (state, cancel, events) = (Arc::clone(&state), Arc::clone(&cancel), events.clone());
            let span = tracing::Span::current();
            move || {
                let _maintenance = maintenance;
                let _span = span.entered();
                // A client with no room misses a step; the result is sent
                // with `send`, waiting for room.
                let mut progress = |progress| {
                    let _ = events.try_send(Ok(progress_event(progress)));
                };
                migrate::check(&state, &repo, &settings, &cancel, &mut progress)
            }
        });
        crate::old_ids::spawn(async move {
            let mut job = job;
            let finished = tokio::select! {
                finished = &mut job => finished,
                // The client went away, or the daemon is stopping: the
                // converter stops at its next check and removes staging.
                () = async {
                    tokio::select! {
                        () = events.closed() => {}
                        () = state.shutdown.cancelled() => {}
                    }
                } => {
                    tracing::info!("cancelling the migration check");
                    cancel.store(true, Ordering::Relaxed);
                    job.await
                }
            };
            let last = match finished {
                Ok(Ok(check)) => Ok(MigrateRepositoryResponse {
                    event: Some(MigrateEvent::Check(check)),
                }),
                // Nobody cancelled what a shutdown stopped, and it may be run again.
                Ok(Err(migrate::MigrateCheckError::Migrate(MigrateError::Cancelled)))
                    if state.shutdown.is_cancelled() =>
                {
                    Err(status(migrate::MigrateCheckError::Stopping))
                }
                Ok(Err(error)) => Err(status(error)),
                Err(error) => Err(Status::internal(format!("the check task failed: {error}"))),
            };
            let _ = events.send(last).await;
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(stream))))
    }

    #[tracing::instrument(skip_all, fields(repo = %request.get_ref().repo, dry_run = request.get_ref().dry_run))]
    async fn collect_garbage(
        &self,
        request: Request<CollectGarbageRequest>,
    ) -> Result<Response<CollectGarbageResponse>, Status> {
        let request = request.into_inner();
        let state = Arc::clone(&self.state);
        // Its own task: a client that stops waiting must not cut GC between
        // abandoning operations and moving the working copies to the new
        // head.
        let task = async move {
            let _maintenance = state.maintenance.try_acquire(Task::Gc).map_err(status)?;
            let repo = if request.repo.trim().is_empty() {
                None
            } else {
                Some(
                    state
                        .manager
                        .resolve_repo(&request.repo)
                        .map_err(status)?
                        .id,
                )
            };
            gc::run(&state, repo, request.dry_run).await.map_err(status)
        };
        let reports = crate::old_ids::spawn(task.instrument(tracing::Span::current()))
            .await
            .map_err(|error| Status::internal(format!("the GC task failed: {error}")))??;
        Ok(Response::new(CollectGarbageResponse {
            reports: reports.iter().map(v1::GcReport::from).collect(),
        }))
    }

    #[tracing::instrument(skip_all, fields(repo = %request.get_ref().repo, dest = %request.get_ref().dest))]
    async fn backup(
        &self,
        request: Request<BackupRequest>,
    ) -> Result<Response<Self::BackupStream>, Status> {
        let request = request.into_inner();
        let repo = self.repo(&request.repo)?;
        let dest = PathBuf::from(request.dest);
        let manifest_path = dest.join(backup::MANIFEST_FILE).display().to_string();
        let state = Arc::clone(&self.state);
        let maintenance = state
            .maintenance
            .try_acquire(Task::Backup)
            .map_err(status)?;
        backup::prepare_dest(&state, &dest).map_err(status)?;
        let (events, stream) = mpsc::channel(PROGRESS_BUFFER);
        let (progress, mut steps) = mpsc::channel(PROGRESS_BUFFER);
        // Its own task: a client that disconnects does not cut the backup
        // between pausing a repository thread and resuming it, or leave a
        // manifest half written.
        let job = crate::old_ids::spawn(
            async move {
                let _maintenance = maintenance;
                backup::run(&state, &dest, repo, progress).await
            }
            .instrument(tracing::Span::current()),
        );
        crate::old_ids::spawn(async move {
            while let Some(step) = steps.recv().await {
                // A client with no room misses a step; the last message is
                // sent with `send`, waiting for room.
                let _ = events.try_send(Ok(step));
            }
            let last = match job.await {
                Ok(Ok(manifest)) => Ok(BackupResponse {
                    repo_id: String::new(),
                    step: BackupStep::Done.into(),
                    files: manifest.repos.iter().map(|repo| repo.files).sum(),
                    bytes: manifest.repos.iter().map(|repo| repo.bytes).sum::<u64>()
                        + manifest.sqlite.bytes,
                    manifest_path,
                }),
                Ok(Err(error)) => {
                    backup::log_failure(&error);
                    Err(status(error))
                }
                Err(error) => Err(Status::internal(format!("the backup task failed: {error}"))),
            };
            let _ = events.send(last).await;
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(stream))))
    }

    #[tracing::instrument(skip_all, fields(repo = %request.get_ref().repo))]
    async fn quiesce(
        &self,
        request: Request<QuiesceRequest>,
    ) -> Result<Response<QuiesceResponse>, Status> {
        let request = request.into_inner();
        let repo = self.repo(&request.repo)?;
        let state = Arc::clone(&self.state);
        let max = request_duration(request.max.as_ref()).unwrap_or(Duration::ZERO);
        // Its own task: a client that stops waiting must not leave the
        // threads paused without a token anyone knows; the auto-resume
        // still ends it.
        let quiesced = crate::old_ids::spawn(
            async move { quiesce::quiesce(&state, repo, max).await }
                .instrument(tracing::Span::current()),
        )
        .await
        .map_err(|error| Status::internal(format!("the quiesce task failed: {error}")))?
        .map_err(status)?;
        Ok(Response::new(QuiesceResponse {
            token: quiesced.token,
            quiesced_at: Some(timestamp(quiesced.quiesced_at)),
            auto_resume_at: Some(timestamp(quiesced.auto_resume_at)),
        }))
    }

    #[tracing::instrument(skip_all)]
    async fn resume(
        &self,
        request: Request<ResumeRequest>,
    ) -> Result<Response<ResumeResponse>, Status> {
        let request = request.into_inner();
        let paused = quiesce::resume(&self.state, request.token.trim()).map_err(status)?;
        Ok(Response::new(ResumeResponse {
            paused_ms: u64::try_from(paused.as_millis()).unwrap_or(u64::MAX),
        }))
    }
}
