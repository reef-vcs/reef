//! `reef.api.v1.DaemonService`: the daemon's own status, and web UI
//! sessions (R2.18).

use std::sync::Arc;

use reef_api::v1::daemon_service_server::DaemonService;
use reef_api::v1::{
    BackendProbe, CreateWebSessionRequest, CreateWebSessionResponse, GetDaemonStatusRequest,
    GetDaemonStatusResponse,
};
use tonic::{Request, Response, Status};

use super::convert::backend;
use crate::backend::{Availability, probe};
use crate::daemon::AppState;
use crate::db::{META_DAEMON_INSTANCE_ID, SCHEMA_VERSION};
use crate::error::status;
use crate::model::WorkspaceState;
use crate::web::WebUi;

/// Serves `DaemonService`.
#[derive(Debug)]
pub struct DaemonStatusService {
    state: Arc<AppState>,
}

impl DaemonStatusService {
    /// A service answering from `state`.
    pub fn new(state: Arc<AppState>) -> DaemonStatusService {
        DaemonStatusService { state }
    }
}

/// The daemon's status, probing the backends unless `skip_backends`: what
/// both the v1 `GetDaemonStatus` and the frozen v0 `Daemon/Status` report.
pub(crate) async fn daemon_status(
    state: &AppState,
    skip_backends: bool,
    socket_only: bool,
) -> Result<GetDaemonStatusResponse, Status> {
    let paths = &state.config.paths;
    let repositories = state.db.repositories().map_err(status)?.len();
    let active_workspaces = state
        .db
        .workspaces(None, &[WorkspaceState::Active])
        .map_err(status)?
        .len();
    let instance_id = state
        .db
        .meta(META_DAEMON_INSTANCE_ID)
        .map_err(status)?
        .unwrap_or_default();
    let backends = if skip_backends {
        Vec::new()
    } else {
        // The base caches are under `<state>/repos`, so this reports what
        // a backend can do there. Whether a workspace root on another
        // volume can clone from them (`~/.reef` symlinked away, #260) is
        // probed at each create and shows as the workspace's `backend`.
        // Probing touches the filesystem, so it runs off the async workers.
        let repos = paths.repos.clone();
        let overlay = state.config.file.workspace.overlay();
        let probes = tokio::task::spawn_blocking(move || probe(&repos, None, &overlay))
            .await
            .map_err(|e| Status::internal(format!("backend probe failed: {e}")))?;
        probes
            .into_iter()
            .map(|probe| {
                let (available, reason) = match probe.availability {
                    Availability::Available => (true, String::new()),
                    Availability::Unavailable(reason) => (false, reason),
                };
                BackendProbe {
                    backend: backend(probe.kind).into(),
                    available,
                    reason,
                    filesystem: probe.filesystem,
                }
            })
            .collect()
    };
    Ok(GetDaemonStatusResponse {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        api_revision: reef_api::API_REVISION,
        instance_id,
        pid: std::process::id(),
        uptime_ms: u64::try_from(state.started.elapsed().as_millis()).unwrap_or(u64::MAX),
        state_dir: paths.state_dir.display().to_string(),
        socket: paths.socket.display().to_string(),
        schema_version: SCHEMA_VERSION,
        repository_count: saturate(repositories),
        active_workspace_count: saturate(active_workspaces),
        backends,
        remote: Some(state.remote.status(&state.config)),
        build: Some(state.build.status()),
        web_ui: Some(WebUi::status(state)),
        disk: Some(Box::new(reef_api::v1::DiskStatus::from(
            &state
                .manager
                .disk_status(crate::disk::Purgeable::Always)
                .await,
        ))),
        pushes_attention: {
            let since = crate::model::Timestamp(
                crate::model::Timestamp::now().0.saturating_sub(
                    i64::try_from(crate::landing::push::ATTENTION_AFTER.as_millis())
                        .unwrap_or(i64::MAX),
                ),
            );
            state
                .db
                .pushes_needing_attention(since)
                .map_or(0, |count| u32::try_from(count).unwrap_or(u32::MAX))
        },
        webhooks: if socket_only {
            state.webhooks.statuses(state)
        } else {
            Vec::new()
        },
    })
}

#[tonic::async_trait]
impl DaemonService for DaemonStatusService {
    async fn get_daemon_status(
        &self,
        request: Request<GetDaemonStatusRequest>,
    ) -> Result<Response<GetDaemonStatusResponse>, Status> {
        let socket_only = request
            .extensions()
            .get::<crate::remote::Caller>()
            .is_none()
            && super::web_of(&request).is_none();
        let skip_backends = request.into_inner().skip_backends;
        Ok(Response::new(
            daemon_status(&self.state, skip_backends, socket_only).await?,
        ))
    }

    async fn create_web_session(
        &self,
        request: Request<CreateWebSessionRequest>,
    ) -> Result<Response<CreateWebSessionResponse>, Status> {
        let request = request.into_inner();
        WebUi::create_session(&self.state, request.launch_file, &request.path)
            .await
            .map(Response::new)
            .map_err(status)
    }
}

fn saturate(count: usize) -> u32 {
    u32::try_from(count).unwrap_or(u32::MAX)
}
