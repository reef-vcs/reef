//! The [`Manager`]: the loaded workspaces, lookups, list and inspect,
//! reloading at daemon start, and repository registration.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use futures::FutureExt as _;
use reef_api::v1::IfNotJj;
use reef_lib::error::ErrorChain;
use reef_lib::jj::oplog::{IMPORT_GIT_HEAD, OpEntry};
use reef_lib::jj::settings::Fsmonitor;
use reef_lib::jj::{
    CommitIdHex, ForgetWorkspaceError, OpKind, OpMeta, OperationIdHex, ReadonlyRepo, UserSettings,
};

use super::reclaim::ending;
use super::{
    Inspected, LastCheck, ManagerError, MountedStores, ReadSnapshot, WorkspaceEntry, op_meta,
};
use crate::backend::fs_util::remove_tree_async;
use crate::backend::{BackendKind, BaseCache, WorkspacePaths, backend_for};
use crate::config::Config;
use crate::db::{Db, DbError, META_REMATERIALIZE_PENDING};
use crate::lease::LeaseManager;
use crate::model::{
    LeaseRecord, ReclaimReason, ReclaimRecord, RepoId, RepositoryRecord, Timestamp, WatcherKind,
    WorkspaceId, WorkspaceRecord, WorkspaceState,
};
use crate::presence::PresenceHub;
use crate::repo::{GitImport, Registered, RepoHandle, RepoRegistry};
use crate::snapshot::index;
use crate::snapshot::{Scheduler, TrackReason};
use crate::store::StoreManager;
use crate::watcher::{WatchError, select_watcher};

/// The `reclaims.detail` of a workspace whose directory was gone at start.
pub(super) const DIRECTORY_MISSING: &str = "directory missing at start";

/// The `reclaims.detail` of an entry-less workspace whose root still has a
/// mount point under it, so its tear-down was skipped and its directory
/// kept.
#[cfg(target_os = "linux")]
const TEAR_DOWN_SKIPPED_MOUNTS: &str = "tear-down skipped: mounts remain";

/// Owns every loaded workspace and runs the workspace operations. One per
/// daemon, in [`crate::AppState::manager`].
pub struct Manager {
    pub(crate) config: Config,
    pub(super) db: Arc<Db>,
    pub(super) repos: Arc<RepoRegistry>,
    pub(super) settings: UserSettings,
    /// [`Manager::settings`] with `fsmonitor.backend = "watchman"`, for the
    /// working copies of Watchman workspaces (R1.14). `None` in a build
    /// without the `watchman` feature.
    watchman_settings: Option<UserSettings>,
    /// One base cache per repository, so concurrent creates share its
    /// per-tree locks.
    bases: Mutex<HashMap<RepoId, Arc<BaseCache>>>,
    /// One lock per repository: creates hold it shared from before they
    /// read the repository's row until their own row is written, and
    /// forgetting the repository holds it exclusively, so a forget never
    /// runs under a create that has no row yet.
    repo_locks: Mutex<HashMap<RepoId, Arc<tokio::sync::RwLock<()>>>>,
    entries: RwLock<HashMap<WorkspaceId, Arc<WorkspaceEntry>>>,
    /// Schedules snapshots and bounds concurrent scans at
    /// `watcher.max_concurrent_scans`.
    pub(super) scheduler: Scheduler,
    /// Issues and renews leases, and reclaims expired ones (R1.15).
    pub(super) leases: Arc<LeaseManager>,
    /// The shared dependency stores (R1.20).
    pub(super) stores: Arc<StoreManager>,
    /// The live presence entries (R2.10).
    pub(super) presence: Arc<PresenceHub>,
    /// Provenance records (R3.04), set once the identity state is up,
    /// before any snapshot can run.
    pub(super) provenance: std::sync::OnceLock<Arc<crate::provenance::Provenance>>,
    /// The build limit (#271), once set: store builds run under it.
    pub(super) build: std::sync::OnceLock<Arc<crate::build::BuildLimit>>,
    /// Disk accounting and the floor (#272).
    pub(super) disk: Arc<crate::disk::Disk>,
}

impl std::fmt::Debug for Manager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Manager")
            .field("loaded", &self.read_entries().len())
            .finish_non_exhaustive()
    }
}

impl Manager {
    /// A manager with nothing loaded yet; [`Manager::load_active`] loads,
    /// [`Scheduler::start`] starts automatic snapshots, and
    /// [`LeaseManager::start_expiry_loop`] starts reclaiming expired leases.
    pub fn new(
        config: Config,
        db: Arc<Db>,
        repos: Arc<RepoRegistry>,
        settings: UserSettings,
    ) -> Arc<Manager> {
        let watchman_settings = match config.jj_settings_for(Fsmonitor::Watchman) {
            Ok(settings) => Some(settings),
            Err(reef_lib::jj::settings::SettingsError::FeatureDisabled(_)) => None,
            Err(error) => {
                tracing::error!(error = %ErrorChain(&error), "cannot build the jj settings for Watchman workspaces");
                None
            }
        };
        Arc::new_cyclic(|manager| {
            let scheduler = Scheduler::new(
                &config.file.watcher,
                config.max_concurrent_scans(),
                manager.clone(),
            );
            let presence = Arc::new(PresenceHub::new(config.presence.clone()));
            let leases = Arc::new(LeaseManager::new(
                config.file.lease.clone(),
                Arc::clone(&db),
                manager.clone(),
                Arc::clone(&presence),
            ));
            let stores = Arc::new(StoreManager::new(&config.paths.state_dir, Arc::clone(&db)));
            let disk = Arc::new(crate::disk::Disk::new(&config));
            Manager {
                config,
                db,
                repos,
                settings,
                watchman_settings,
                bases: Mutex::new(HashMap::new()),
                repo_locks: Mutex::new(HashMap::new()),
                entries: RwLock::new(HashMap::new()),
                scheduler,
                leases,
                stores,
                presence,
                provenance: std::sync::OnceLock::new(),
                build: std::sync::OnceLock::new(),
                disk,
            }
        })
    }

    /// Records provenance for this manager's snapshots from now on (R3.04).
    pub fn set_provenance(&self, provenance: Arc<crate::provenance::Provenance>) {
        let _ = self.provenance.set(provenance);
    }

    /// The provenance state, once set.
    pub fn provenance(&self) -> Option<&Arc<crate::provenance::Provenance>> {
        self.provenance.get()
    }

    /// Sets the build limit (#271) store builds run under; once, at start.
    pub fn set_build(&self, build: Arc<crate::build::BuildLimit>) {
        let _ = self.build.set(build);
    }

    /// The build limit, once set.
    pub fn build(&self) -> Option<&Arc<crate::build::BuildLimit>> {
        self.build.get()
    }

    /// The snapshot scheduler.
    pub fn scheduler(&self) -> &Scheduler {
        &self.scheduler
    }

    /// The lease manager.
    pub fn leases(&self) -> &Arc<LeaseManager> {
        &self.leases
    }

    /// The live presence entries (R2.10).
    pub fn presence(&self) -> &Arc<PresenceHub> {
        &self.presence
    }

    /// The metadata database.
    pub(crate) fn db(&self) -> &Db {
        &self.db
    }

    /// Replaces a loaded workspace's snapshot spec and re-watches it with
    /// the new skip list. Create sets the spec from `reef.toml` (R1.19);
    /// tests set it here.
    #[cfg(any(test, feature = "testing"))]
    pub async fn set_snapshot_spec(
        &self,
        id: WorkspaceId,
        spec: super::SnapshotSpec,
    ) -> Result<(), ManagerError> {
        let entry = self.entry(id).ok_or(ManagerError::NotLoaded(id))?;
        *entry.spec.lock().unwrap_or_else(PoisonError::into_inner) = spec;
        self.scheduler.rewatch(id).await;
        Ok(())
    }

    /// The loaded workspace with this id: every `active` workspace whose
    /// repository is open.
    pub fn entry(&self, id: WorkspaceId) -> Option<Arc<WorkspaceEntry>> {
        self.read_entries().get(&id).cloned()
    }

    /// The active workspaces of `repo`, by id (issue #248's follower).
    pub(crate) fn active_in(&self, repo: RepoId) -> Vec<WorkspaceId> {
        let mut ids: Vec<WorkspaceId> = self
            .read_entries()
            .values()
            .filter(|entry| {
                let record = entry.record();
                record.repo_id == repo && record.state == WorkspaceState::Active
            })
            .map(|entry| entry.paths.id)
            .collect();
        ids.sort();
        ids
    }

    /// How many workspaces are loaded.
    pub fn loaded(&self) -> usize {
        self.read_entries().len()
    }

    pub(super) fn read_entries(
        &self,
    ) -> std::sync::RwLockReadGuard<'_, HashMap<WorkspaceId, Arc<WorkspaceEntry>>> {
        self.entries.read().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn insert_entry(&self, id: WorkspaceId, entry: Arc<WorkspaceEntry>) {
        self.entries
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, entry);
    }

    pub(super) fn remove_entry(&self, id: WorkspaceId) {
        self.entries
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
    }

    /// The repository's base cache.
    pub fn base_cache(&self, repo: RepoId) -> Arc<BaseCache> {
        let mut bases = self.bases.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(bases.entry(repo).or_insert_with(|| {
            Arc::new(BaseCache::new(
                Arc::clone(&self.db),
                &self.config.paths.repo_dir(repo),
                repo,
            ))
        }))
    }

    /// The repository's create/forget lock (see `repo_locks`); GC holds it
    /// exclusively too (R1.17).
    pub(crate) fn repo_lock(&self, repo: RepoId) -> Arc<tokio::sync::RwLock<()>> {
        let mut locks = self
            .repo_locks
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Arc::clone(locks.entry(repo).or_default())
    }

    /// The jj settings a working copy watched by `watcher` is loaded with.
    pub(super) fn wc_settings(&self, watcher: WatcherKind) -> Result<UserSettings, ManagerError> {
        match watcher {
            WatcherKind::Notify => Ok(self.settings.clone()),
            WatcherKind::Watchman => self.watchman_settings.clone().ok_or(ManagerError::Watcher(
                WatchError::FeatureDisabled("watchman"),
            )),
        }
    }

    /// The watcher a new workspace of `repo` gets; see [`select_watcher`].
    pub(super) fn watcher_for(&self, repo: &RepositoryRecord) -> Result<WatcherKind, ManagerError> {
        Ok(select_watcher(
            &self.config.file.watcher,
            repo.tracked_files,
        )?)
    }

    /// Counts a registered, open repository's tracked files if they were
    /// not counted yet (at registration, or at the first start after
    /// R1.14), stores the count, and logs which watcher its new workspaces
    /// get. Returns the record with the count. Failures are logged; the
    /// repository is then treated as uncounted (below the threshold).
    pub async fn prepare_watcher(&self, mut record: RepositoryRecord) -> RepositoryRecord {
        let id = record.id;
        if record.tracked_files.is_none() {
            let counted = match self.repos.get(id) {
                Some(handle) => handle
                    .call(|head| head.repo.tracked_file_count())
                    .await
                    .map_err(ManagerError::from)
                    .and_then(|counted| counted.map_err(ManagerError::from)),
                None => Err(self.not_open(id)),
            };
            match counted {
                Ok(count) => match self.db.set_repository_tracked_files(id, count) {
                    Ok(()) => record.tracked_files = Some(count),
                    Err(error) => {
                        tracing::error!(repo = %id, error = %ErrorChain(&error), "cannot record the tracked file count");
                    }
                },
                Err(error) => {
                    tracing::error!(repo = %id, error = %ErrorChain(&error), "cannot count the repository's tracked files");
                }
            }
        }
        let backend = self.config.file.watcher.backend.as_str();
        let threshold = self.config.file.watcher.watchman_threshold_files;
        match self.watcher_for(&record) {
            Ok(kind) => tracing::info!(
                repo = %id,
                tracked_files_count = record.tracked_files,
                watchman_threshold_files = threshold,
                backend,
                watcher = kind.as_str(),
                "watcher selected for the repository's new workspaces"
            ),
            Err(error) => tracing::warn!(
                repo = %id,
                tracked_files_count = record.tracked_files,
                backend,
                error = %ErrorChain(&error),
                "no watcher for the repository's new workspaces; creating one fails until this is fixed"
            ),
        }
        record
    }

    /// The repository's thread.
    pub(crate) fn handle(&self, repo: RepoId) -> Result<RepoHandle, ManagerError> {
        self.repos.get(repo).ok_or_else(|| self.not_open(repo))
    }

    /// Why a repository has no thread, read from its row and the disk.
    fn not_open(&self, id: RepoId) -> ManagerError {
        match self.db.repository(id) {
            Ok(record) if matches!(record.root.try_exists(), Ok(false)) => ManagerError::RepoGone {
                id,
                root: record.root,
            },
            _ => ManagerError::RepoNotOpen(id),
        }
    }

    /// The loaded entry of an `active` workspace, or why there is none.
    pub(super) fn active_entry(
        &self,
        id: WorkspaceId,
    ) -> Result<Arc<WorkspaceEntry>, ManagerError> {
        self.loaded_entry(id, false)
    }

    /// The loaded entry of an `active` workspace (or a `releasing` one, with
    /// `releasing_ok`), or why there is none.
    pub(super) fn loaded_entry(
        &self,
        id: WorkspaceId,
        releasing_ok: bool,
    ) -> Result<Arc<WorkspaceEntry>, ManagerError> {
        if let Some(entry) = self.entry(id) {
            let record = entry.record();
            let state = record.state;
            let allowed = state == WorkspaceState::Active
                || (releasing_ok && state == WorkspaceState::Releasing);
            if !allowed {
                return Err(ManagerError::NotActive {
                    id,
                    repo: record.repo_id,
                    state,
                });
            }
            return Ok(entry);
        }
        let record = self.db.workspace(id)?;
        if record.state != WorkspaceState::Active {
            return Err(ManagerError::NotActive {
                id,
                repo: record.repo_id,
                state: record.state,
            });
        }
        if self.repos.get(record.repo_id).is_some() {
            // Skipped at start (an unknown backend name), or a create that
            // has written its row and not yet its entry.
            return Err(ManagerError::NotLoaded(id));
        }
        Err(self.not_open(record.repo_id))
    }

    /// The operation `id` of `repo`, read on the repository's
    /// thread: a response reports an operation it wrote in full (R2.01).
    pub async fn operation(
        &self,
        repo: RepoId,
        id: OperationIdHex,
    ) -> Result<OpEntry, ManagerError> {
        let entry = self
            .handle(repo)?
            .call_async(move |head| async move { head.repo.operation(&id).await }.boxed_local())
            .await??;
        Ok(entry)
    }

    /// The repository a request's `repo` field names: a repo id, a unique
    /// id prefix, or an absolute path inside a registered root.
    pub fn resolve_repo(&self, text: &str) -> Result<RepositoryRecord, ManagerError> {
        let text = text.trim();
        if text.is_empty() {
            return Err(ManagerError::RepoRequired);
        }
        let path = Path::new(text);
        if path.is_absolute() {
            // Registered roots are canonical; a path that does not exist is
            // compared as given.
            let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
            return self
                .db
                .repository_containing(&path)?
                .ok_or(ManagerError::NotRegistered(path));
        }
        Ok(self.db.repository_by_prefix(text)?)
    }

    /// The workspace a request names by id or unique prefix, in the
    /// repository `repo` names, or in any repository when `repo` is empty.
    /// An absolute path names the active workspace whose directory is it
    /// or contains it (R1.26: `reef here` from a shell that `cd`'d in).
    pub fn resolve_workspace(
        &self,
        repo: &str,
        workspace: &str,
    ) -> Result<WorkspaceRecord, ManagerError> {
        let workspace = workspace.trim();
        if workspace.is_empty() {
            return Err(ManagerError::WorkspaceRequired);
        }
        let repo = if repo.trim().is_empty() {
            None
        } else {
            Some(self.resolve_repo(repo)?.id)
        };
        let path = Path::new(workspace);
        if path.is_absolute() {
            // Workspace paths are canonical; a path that does not exist is
            // compared as given.
            let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
            return self
                .db
                .active_workspace_containing(&path)?
                .filter(|record| repo.is_none_or(|repo| record.repo_id == repo))
                .ok_or_else(|| {
                    DbError::NotFound {
                        what: "workspace containing",
                        id: path.display().to_string(),
                    }
                    .into()
                });
        }
        Ok(self.db.workspace_by_prefix(repo, workspace)?)
    }

    /// Registers the repository containing `path`; see
    /// [`RepoRegistry::register`]. With `take_in_git`, a repository
    /// registered before takes in what git has that jj lacks; only a person
    /// asking to register wants that (#812).
    pub async fn register_repository(
        &self,
        path: PathBuf,
        if_not_jj: IfNotJj,
        take_in_git: bool,
        agent: Option<String>,
    ) -> Result<Registered, ManagerError> {
        let repos = Arc::clone(&self.repos);
        let db = Arc::clone(&self.db);
        let settings = self.settings.clone();
        let caller = agent.clone();
        let registered = tokio::task::spawn_blocking(move || {
            repos.register(&db, &path, &settings, if_not_jj, agent.as_deref())
        })
        .await??;
        ensure_repo_dir(&self.config.paths.repo_dir(registered.record.id)).await;
        let id = registered.record.id;
        let imported = if registered.already_registered && take_in_git {
            self.take_in_git(id, caller).await?
        } else {
            // A `.jj` made by this call has nothing to hide, and takes the
            // branches and tags in, or the next registration would report
            // them as news. A jj repository that was there before is jj's to
            // import. The registration stands either way.
            if registered.initialized_jj
                && let Err(error) = self.take_in_git(id, caller).await
            {
                tracing::warn!(
                    repo = %id,
                    error = %ErrorChain(&error),
                    "cannot take git's branches and tags into a new repository"
                );
            }
            GitImport::default()
        };
        Ok(Registered {
            imported,
            record: self.prepare_watcher(registered.record).await,
            ..registered
        })
    }

    /// Takes in what git has that jj's view lacks: a `HEAD` git moved, then
    /// its branches and tags, as `jj` does before a command in a colocated
    /// repository. Nothing for a repository with no git store.
    async fn take_in_git(
        &self,
        repo: RepoId,
        agent: Option<String>,
    ) -> Result<GitImport, ManagerError> {
        let lock = self.repo_lock(repo);
        let _shared = lock.read().await;
        let handle = self.handle(repo)?;
        if handle.backend_kind() != reef_lib::jj::BackendKind::Git {
            return Ok(GitImport::default());
        }
        let mut head_moved = OpMeta::new(OpKind::Other, IMPORT_GIT_HEAD);
        head_moved.agent.clone_from(&agent);
        let refs = super::create::import_meta(None, agent.as_deref());
        handle
            .call_async(move |head| {
                async move {
                    head.reload().await?;
                    let taken = head.repo.take_in_git(&head_moved, &refs).await?;
                    Ok::<_, ManagerError>(GitImport {
                        branches: taken.branches,
                        tags: taken.tags,
                        head: taken.head,
                        abandoned: taken.abandoned_commits,
                        unreadable: taken.unreadable,
                    })
                }
                .boxed_local()
            })
            .await?
    }

    /// Forgets a repository (refused while any of its workspaces is active),
    /// stops its thread, and removes its state directory (base cache,
    /// leftover workspace trash) in the background.
    pub async fn forget_repository(&self, id: RepoId) -> Result<RepositoryRecord, ManagerError> {
        self.forget_repository_holding(id, None).await
    }

    /// [`Manager::forget_repository`], holding `artifacts`, the
    /// repository's artifact lock, from after the create lock until the
    /// state directory is gone (R3.02): no upload commits a row and a file
    /// that outlive the repository. The order is GC's, create lock first.
    pub async fn forget_repository_holding(
        &self,
        id: RepoId,
        artifacts: Option<Arc<crate::artifacts::ArtifactLock>>,
    ) -> Result<RepositoryRecord, ManagerError> {
        let lock = self.repo_lock(id);
        let _exclusive = lock.write().await;
        let _artifacts = match &artifacts {
            Some(artifacts) => Some(artifacts.acquire(crate::artifacts::Holder::Forget).await),
            None => None,
        };
        // Refused here, under the create lock, so the refusal can name the
        // workspaces and the command that ends them. The database guard in
        // `delete_repository` stays as the backstop.
        let live = self.db.workspaces(
            Some(id),
            &[WorkspaceState::Active, WorkspaceState::Releasing],
        )?;
        if !live.is_empty() {
            let repository_open = self.repos.get(id).is_some();
            return Err(ManagerError::RepositoryHasWorkspaces {
                id,
                workspaces: live.into_iter().map(|record| record.id).collect(),
                repository_open,
                repository_gone: !repository_open
                    && matches!(self.db.repository(id), Ok(record) if matches!(record.root.try_exists(), Ok(false))),
            });
        }
        let record = self.repos.forget(&self.db, id)?;
        self.presence.end_repository(id);
        self.bases
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        let repo_dir = self.config.paths.repo_dir(id);
        match remove_tree_async(&repo_dir).await {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => tracing::warn!(
                repo = %id,
                path = %repo_dir.display(),
                %error,
                "cannot remove the forgotten repository's state directory"
            ),
        }
        // Under `~/.reef` (#260) only trash and an empty directory go: a
        // repository registered before #260 may share its directory with
        // another one's workspaces.
        if self.config.workspace_base.is_some() {
            let ws_root = self.config.workspace_root(id);
            match tokio::task::spawn_blocking(move || clear_workspace_root(&ws_root)).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => tracing::warn!(
                    repo = %id,
                    %error,
                    "cannot clear the forgotten repository's workspace directory"
                ),
                Err(error) => {
                    tracing::warn!(repo = %id, %error, "workspace directory cleanup panicked");
                }
            }
        }
        Ok(record)
    }

    /// Workspaces in `repo` (every repository if `None`), in one of
    /// `states` (any if empty), held by `owner` (anyone if `None`), oldest
    /// first, each with its lease ([`Manager::lease_of`]). Reads the
    /// database only.
    pub fn list(
        &self,
        repo: Option<RepoId>,
        states: &[WorkspaceState],
        owner: Option<&str>,
    ) -> Result<Vec<(WorkspaceRecord, Option<LeaseRecord>)>, ManagerError> {
        self.db
            .workspaces(repo, states)?
            .into_iter()
            .filter(|record| owner.is_none_or(|owner| record.owner == owner))
            .map(|record| {
                let lease = self.lease_of(&record)?;
                Ok((record, lease))
            })
            .collect()
    }

    /// The workspace's lease: its unended one, or for a released or
    /// reclaimed workspace the one it ended with.
    pub fn lease_of(&self, record: &WorkspaceRecord) -> Result<Option<LeaseRecord>, ManagerError> {
        Ok(match record.lease_id {
            Some(lease) => Some(self.db.lease(lease)?),
            None if record.state.is_terminal() => self.db.last_lease(record.id)?,
            None => None,
        })
    }

    /// One workspace from the database, with its disk usage from its
    /// backend, the other active workspaces on its change, and its indexed
    /// snapshots (R1.16). With
    /// `snapshot_first`, snapshots first as a read does
    /// ([`Manager::snapshot_for_read`]) if the workspace is active (a
    /// released one has nothing to snapshot).
    /// Without `measure_disk`, leaves the disk usage out rather than walk
    /// the directory (`reef here`, R1.26). `agent` is the snapshot's, as
    /// [`Manager::snapshot`]'s.
    pub async fn inspect(
        &self,
        id: WorkspaceId,
        snapshot_first: bool,
        measure_disk: bool,
        agent: Option<String>,
    ) -> Result<Inspected, ManagerError> {
        let active = self.db.workspace(id)?.state == WorkspaceState::Active;
        let op_id = if snapshot_first && active {
            // From the status index, as every read that snapshots first
            // (R2.23).
            let answer = self
                .snapshot_for_read(id, std::time::Instant::now(), agent, None)
                .await?;
            match answer.snapshot {
                ReadSnapshot::Taken(snapshot) => {
                    snapshot.changed.then(|| snapshot.op_id.to_string())
                }
                ReadSnapshot::Clean | ReadSnapshot::Covered => None,
            }
        } else {
            None
        };
        let record = self.db.workspace(id)?;
        let lease = self.lease_of(&record)?;
        // One walk (#272): `DiskUsage` as always, and the kept figure.
        let disk_usage = if measure_disk && record.state == WorkspaceState::Active {
            self.measure_disk(id, super::disk::Priority::Request)
                .await
                .map(|walked| crate::backend::DiskUsage {
                    allocated_bytes: walked.changed_bytes(),
                    files_changed: walked.files_changed,
                })
        } else {
            None
        };
        let other_workspaces_on_change = self
            .db
            .workspaces(Some(record.repo_id), &[WorkspaceState::Active])?
            .into_iter()
            .filter(|other| other.id != record.id && other.change_id == record.change_id)
            .map(|other| other.id)
            .collect();
        let (snapshot_count, local_snapshot_count) = index::counts(&self.db, id)?;
        let recent_snapshots = index::recent(&self.db, id, index::RECENT_LIMIT)?;
        let stores = self
            .entry(id)
            .map(|entry| entry.stores())
            .unwrap_or_default();
        Ok(Inspected {
            record,
            lease,
            disk_usage,
            other_workspaces_on_change,
            op_id,
            snapshot_count,
            local_snapshot_count,
            recent_snapshots,
            stores,
        })
    }

    /// Loads every `active` and `releasing` workspace at daemon start:
    /// reopens its jj handle on its repository's thread and re-selects its
    /// backend by the stored name, without probing. A `releasing` one, whose
    /// release the daemon died in, is loaded as it is, untracked, and the
    /// next reclaim of it finishes it ([`Manager::reclaim`]): it may be past
    /// its forget (#312), so it does not go back to `active`. A workspace
    /// whose directory is gone is reclaimed (`reclaims.detail` = "directory
    /// missing at start"), since nothing can be snapshotted; if that cannot
    /// be recorded, the next reclaim of it retries. One whose jj handle
    /// cannot be reopened is loaded without it ([`ManagerError::NotLoaded`]
    /// for snapshots; a release without a final snapshot removes it).
    /// Workspaces of a repository that failed to open are skipped. Returns
    /// how many were loaded.
    ///
    /// After a restore (`meta.rematerialize_pending`, R1.18), every one is
    /// rematerialized first (`workspace/rematerialize.rs`): a missing
    /// directory is rebuilt, and every working copy is recreated, since a
    /// surviving one may name an operation the restore took back. One that
    /// fails or cannot be loaded is logged and left unloaded, not
    /// reclaimed, and the flag stays set so the next start tries again. It
    /// is cleared once every one succeeds.
    pub async fn load_active(&self) -> Result<usize, ManagerError> {
        let rows = self
            .db
            .workspaces(None, &[WorkspaceState::Active, WorkspaceState::Releasing])?;
        let rematerialize = self.db.meta(META_REMATERIALIZE_PENDING)?.is_some();
        let mut rematerialize_failed = false;
        let mut loaded = 0;
        for mut record in rows {
            let id = record.id;
            let releasing = record.state == WorkspaceState::Releasing;
            if releasing {
                tracing::warn!(workspace_id = %id, "release was interrupted; the next reclaim of the workspace finishes it");
            }
            let Some(handle) = self.repos.get(record.repo_id) else {
                tracing::error!(
                    workspace_id = %id,
                    repo = %record.repo_id,
                    "the workspace's repository is not open; workspace not loaded"
                );
                rematerialize_failed |= rematerialize;
                continue;
            };
            if rematerialize {
                if let Err(error) = self.rematerialize(&mut record, &handle).await {
                    tracing::error!(
                        workspace_id = %id,
                        error = %ErrorChain(&error),
                        "cannot rematerialize the workspace after a restore; it is not loaded"
                    );
                    rematerialize_failed = true;
                    continue;
                }
            } else if !self.directory_found_at_start(&record, &handle).await {
                continue;
            }
            let kind = match record.backend.parse::<BackendKind>() {
                Ok(kind) => kind,
                Err(error) => {
                    tracing::error!(workspace_id = %id, error = %error, "workspace not loaded");
                    rematerialize_failed |= rematerialize;
                    continue;
                }
            };
            let paths = WorkspacePaths::at(id, record.path.clone(), record.state_dir.clone());
            let settings = match self.wc_settings(record.watcher) {
                Ok(settings) => settings,
                Err(error) => {
                    // Scans are full ones, and the watcher is missing too,
                    // so the workspace lives on the fallback timer.
                    tracing::warn!(
                        workspace_id = %id,
                        watcher = record.watcher.as_str(),
                        error = %ErrorChain(&error),
                        "loading the workspace without its watcher's jj settings"
                    );
                    self.settings.clone()
                }
            };
            let generation = handle.generation();
            let jj = self.reopen(&handle, &paths, settings).await;
            let spec = base_spec(&handle, &record).await;
            let loaded_stores = self.load_stores(&handle, &record).await;
            let mark_written = self.apply_restart_attention(&mut record, loaded_stores.attention);
            let checked = loaded_stores.checked.filter(|_| mark_written);
            let entry = WorkspaceEntry {
                record: Mutex::new(record),
                paths,
                backend: backend_for(kind, &self.config.file.workspace.overlay()),
                jj: Arc::new(Mutex::new(jj)),
                jj_generation: AtomicU64::new(generation),
                repo: handle,
                scan_lock: tokio::sync::Mutex::new(()),
                last_scan: Mutex::new(None),
                spec: Mutex::new(spec),
                // The restart check recorded the row's commit when it could
                // read the lockfile ids there, mounted a store and wrote its
                // mark; otherwise the first snapshot checks them (#645).
                stores: Mutex::new(MountedStores {
                    stores: loaded_stores.stores,
                    checked,
                }),
                unfinished: Mutex::new(None),
                follow_pending: std::sync::atomic::AtomicBool::new(false),
                last_check: LastCheck::default(),
            };
            self.insert_entry(id, Arc::new(entry));
            if !releasing {
                self.scheduler.track(id, TrackReason::Loaded).await;
            }
            // Writes while the daemon was down are unknown (#272).
            self.disk.track(id, true);
            loaded += 1;
        }
        if rematerialize && !rematerialize_failed {
            self.db.delete_meta(META_REMATERIALIZE_PENDING)?;
            tracing::info!("restore finished: every active workspace is rematerialized");
        }
        Ok(loaded)
    }

    /// The workspace's jj handle, loaded at the repository thread's head
    /// (each snapshot reloads it there anyway), with a working copy an
    /// interrupted GC stranded moved to that head; `None` (logged) if it
    /// cannot be reopened.
    async fn reopen(
        &self,
        handle: &RepoHandle,
        paths: &WorkspacePaths,
        settings: UserSettings,
    ) -> Option<reef_lib::jj::Repo> {
        let id = paths.id;
        let root = paths.root.clone();
        let state_dir = paths.state_dir.clone();
        let opened = handle
            .call_async(move |head| {
                async move {
                    head.refresh().await?;
                    let mut ws = head.repo.open_workspace_with(&root, &state_dir, &settings)?;
                    // A GC cut short by a crash can leave the working copy
                    // on an abandoned operation (R1.17).
                    if let Err(error) = ws.rebind_if_stranded().await {
                        tracing::warn!(workspace_id = %id, error = %ErrorChain(&error), "cannot check the working copy's operation");
                    }
                    Ok::<_, ManagerError>(ws)
                }
                .boxed_local()
            })
            .await;
        match opened {
            Ok(Ok(ws)) => Some(ws),
            Ok(Err(error)) => {
                tracing::error!(workspace_id = %id, error = %ErrorChain(&error), "cannot reopen the workspace");
                None
            }
            Err(error) => {
                tracing::error!(workspace_id = %id, error = %ErrorChain(&error), "cannot reopen the workspace");
                None
            }
        }
    }

    /// The repository thread's head, refreshed first ([`RepoHead::refresh`])
    /// if `refresh`, else as it stands (a reopen that failed after a panic
    /// is retried either way), with the workspace's jj handle reopened on
    /// the repository's
    /// store if the thread has reopened the repository after a panicked job
    /// since the handle was opened (#63). The handle shares the store it was
    /// opened on, and a panic inside jj-lib can leave that store's locks
    /// poisoned, failing every scan until the daemon restarts. The
    /// generations are compared in the same job that reads the head, so a
    /// reopen queued ahead of it is seen; one landing after it fails one scan, and
    /// the next renews. A handle that is gone (released, or not reopened at
    /// start) stays gone. The caller holds the workspace's scan lock.
    ///
    /// [`RepoHead::refresh`]: crate::repo::RepoHead::refresh
    pub(super) async fn workspace_head(
        &self,
        entry: &Arc<WorkspaceEntry>,
        refresh: bool,
    ) -> Result<Arc<ReadonlyRepo>, ManagerError> {
        Ok(self.workspace_head_with(entry, refresh, || ()).await?.0)
    }

    /// [`Manager::workspace_head`], with `with` run at the end of the job
    /// that reads the head, once that succeeded: what `with` reads is as
    /// of that head.
    pub(super) async fn workspace_head_with<T: Send + 'static>(
        &self,
        entry: &Arc<WorkspaceEntry>,
        refresh: bool,
        with: impl FnOnce() -> T + Send + 'static,
    ) -> Result<(Arc<ReadonlyRepo>, T), ManagerError> {
        let id = entry.paths.id;
        let loaded = entry
            .jj
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some();
        let opened_at = entry.jj_generation.load(Ordering::Relaxed);
        // As at start, a Watchman workspace whose settings cannot be built
        // falls back to the default ones (logged by `load_active`).
        let settings = self
            .wc_settings(entry.record().watcher)
            .unwrap_or_else(|_| self.settings.clone());
        let root = entry.paths.root.clone();
        let state_dir = entry.paths.state_dir.clone();
        let (head, renewed, with) = entry
            .repo
            .call_async(move |head| {
                async move {
                    let readonly = if refresh || head.reopen_pending() {
                        head.refresh().await?
                    } else {
                        head.readonly()
                    };
                    let generation = head.generation();
                    if !loaded || generation == opened_at {
                        return Ok((readonly, None, with()));
                    }
                    let ws = head
                        .repo
                        .open_workspace_with(&root, &state_dir, &settings)?;
                    Ok::<_, ManagerError>((readonly, Some((ws, generation)), with()))
                }
                .boxed_local()
            })
            .await??;
        if let Some((ws, generation)) = renewed {
            let entry = Arc::clone(entry);
            tokio::task::spawn_blocking(move || {
                let mut guard = entry.jj.lock().unwrap_or_else(PoisonError::into_inner);
                if guard.is_some() {
                    *guard = Some(ws);
                    entry.jj_generation.store(generation, Ordering::Relaxed);
                    tracing::info!(workspace_id = %id, "workspace reopened after its repository was");
                }
            })
            .await?;
        }
        Ok((head, with))
    }

    /// At start, whether `record`'s directory is there to load. One that
    /// is gone is reclaimed. Any other error reading it, such as a
    /// permissions error or a volume not mounted yet, says nothing about
    /// the directory, so the workspace is left unloaded rather than ended
    /// with its files still there (#323).
    async fn directory_found_at_start(
        &self,
        record: &WorkspaceRecord,
        handle: &RepoHandle,
    ) -> bool {
        let id = record.id;
        let Err(error) = std::fs::symlink_metadata(&record.path) else {
            return true;
        };
        if error.kind() != io::ErrorKind::NotFound {
            tracing::error!(
                workspace_id = %id,
                path = %record.path.display(),
                error = %error,
                "cannot read the workspace directory; workspace not loaded"
            );
            return false;
        }
        if let Err(error) = self
            .reclaim_missing(
                record,
                Some(handle),
                ReclaimReason::Gc,
                DIRECTORY_MISSING,
                &record.owner,
                false,
            )
            .await
        {
            tracing::error!(workspace_id = %id, error = %ErrorChain(&error), "cannot record the reclaim");
        }
        false
    }

    /// Reclaims a workspace whose directory is gone, or whose repository has
    /// no handle, for `reason`: forgets its jj workspace as `agent` when
    /// there is a handle (a failure is logged), removes its state directory,
    /// tears its directory down if `root_exists`, then ends its lease and
    /// logs the reclaim with `detail`. Returns the operation that forgot the
    /// jj workspace, if any. If the end cannot be recorded, the row stays as
    /// it was, and the next reclaim of it, or the next start, retries.
    #[allow(
        clippy::too_many_arguments,
        reason = "one record, its optional thread, and the release spec's fields"
    )]
    pub(super) async fn reclaim_missing(
        &self,
        record: &WorkspaceRecord,
        handle: Option<&RepoHandle>,
        reason: ReclaimReason,
        detail: &str,
        agent: &str,
        root_exists: bool,
    ) -> Result<Option<String>, ManagerError> {
        let id = record.id;
        tracing::error!(
            workspace_id = %id,
            path = %record.path.display(),
            "workspace has no loaded entry; reclaiming it"
        );
        let release_op_id = if let Some(handle) = handle {
            forget_jj_workspace(
                handle,
                id,
                "reef: release workspace {id} (directory missing)",
                agent,
            )
            .await
            .unwrap_or_else(|error| {
                tracing::error!(workspace_id = %id, error = %ErrorChain(&error), "cannot forget the jj workspace");
                None
            })
        } else {
            tracing::warn!(
                workspace_id = %id,
                "the workspace's repository is not open; cannot forget its jj workspace"
            );
            None
        };
        let mut details = vec![detail.to_owned()];
        if root_exists {
            self.tear_down_orphan(record, &mut details).await;
        }
        remove_state_dir(&record.state_dir).await;
        let (state, lease_end) = ending(reason);
        let reclaim = ReclaimRecord {
            id: 0,
            repo_id: record.repo_id,
            workspace_id: id,
            reason,
            final_op_id: None,
            snapshot_taken: false,
            freed_bytes: None,
            at: Timestamp::now(),
            detail: Some(details.join("; ")),
        };
        self.db.finish_workspace(id, state, lease_end, &reclaim)?;
        self.disk.forget(id);
        self.presence.end_workspace(id);
        if let Some(provenance) = self.provenance.get() {
            provenance.end(id);
        }
        Ok(release_op_id)
    }

    /// Tears down a workspace with no loaded entry, whose repository is not
    /// open, using the backend its row names. A failure is logged and
    /// recorded in `details`: the reclaim still ends the workspace, and the
    /// directory then stays for a person to remove.
    ///
    /// With no entry there are no `entry.stores`, and
    /// [`WorkspacePaths::at`] leaves `store_mounts` empty, so a Linux
    /// workspace whose read-only bind-mount stores are still mounted inside
    /// its root is not unmounted by `Manager::unmount_stores`; the detach
    /// below is what takes them off. Were one left, the clone and copy
    /// backends' tear down renames the root to `<root>.trash-<nanos>`:
    /// `vfs_rename` checks only whether the renamed dentry is a mountpoint,
    /// not a mount below it, so the rename succeeds. The background
    /// `delete_trash` then walks the trash with `remove_dir_all`, which
    /// treats mounts as directories: it unlinks the sealed store's files
    /// through the mount, fails the `rmdir` of the mount point with `EBUSY`,
    /// and logs `cannot delete trash; the next daemon start retries`. This
    /// function has already seen `Ok(())`, so the reclaim reports success,
    /// not a tear-down failure. The files removed are the store's cache
    /// under `<state>/stores/<name>/<hash>`, which is rebuildable; no
    /// workspace edit is touched, and the trash directory and mount remain
    /// until a person removes them. A loaded workspace unmounts its stores
    /// (`Manager::unmount_stores`) first. For an overlay workspace the root
    /// is itself a mountpoint, so `unmount_root` runs first and no rename
    /// happens.
    ///
    /// On Linux it first detaches every mount strictly under the root, from
    /// the mount table, and tears down only if none remains; a mount it
    /// cannot detach, or one under a symlinked path, keeps the directory and
    /// is recorded as `tear-down skipped: mounts remain` (#449).
    async fn tear_down_orphan(&self, record: &WorkspaceRecord, details: &mut Vec<String>) {
        #[cfg(target_os = "linux")]
        {
            let root = std::fs::canonicalize(&record.path).unwrap_or_else(|error| {
                tracing::debug!(
                    workspace_id = %record.id,
                    path = %record.path.display(),
                    %error,
                    "cannot resolve the workspace directory; using its recorded path"
                );
                record.path.clone()
            });
            let detach = root.clone();
            match tokio::task::spawn_blocking(move || {
                crate::backend::fs_util::detach_mounts_under(&detach, false)
            })
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::warn!(
                        workspace_id = %record.id,
                        %error,
                        "cannot detach the mounts under the workspace"
                    );
                    details.push(format!("unmount failed: {error}"));
                }
                Err(error) => {
                    tracing::warn!(workspace_id = %record.id, %error, "the unmount task failed");
                    details.push(format!("unmount task failed: {error}"));
                }
            }
            if let Some(mount) = mount_under(&root) {
                tracing::warn!(
                    workspace_id = %record.id,
                    mount = %mount.display(),
                    "a mount remains under the workspace; keeping its directory"
                );
                details.push(TEAR_DOWN_SKIPPED_MOUNTS.to_owned());
                return;
            }
        }
        let kind = match record.backend.parse::<BackendKind>() {
            Ok(kind) => kind,
            Err(error) => {
                tracing::error!(workspace_id = %record.id, %error, "cannot tell the workspace's backend; keeping its directory");
                details.push(format!("workspace directory kept: {error}"));
                return;
            }
        };
        let paths = WorkspacePaths::at(record.id, record.path.clone(), record.state_dir.clone());
        let backend = backend_for(kind, &self.config.file.workspace.overlay());
        match tokio::task::spawn_blocking(move || backend.tear_down(&paths)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::error!(
                    workspace_id = %record.id,
                    error = %ErrorChain(&error),
                    "cannot remove the workspace directory"
                );
                details.push(format!("tear-down failed: {}", ErrorChain(&error)));
            }
            Err(error) => {
                tracing::error!(workspace_id = %record.id, %error, "the tear-down task failed");
                details.push(format!("tear-down task failed: {error}"));
            }
        }
    }
}

/// On Linux, a mount point strictly under `root`, as `/proc/self/mounts`
/// names it. None if the mount table cannot be read: the caller then tears
/// down as before.
#[cfg(target_os = "linux")]
fn mount_under(root: &Path) -> Option<PathBuf> {
    let mounts: Vec<PathBuf> = crate::backend::overlay::mounts()
        .ok()?
        .into_iter()
        .map(|mount| mount.mountpoint)
        .collect();
    mount_under_in(root, &mounts)
}

/// [`mount_under`] over a given list: strictly under `root`, compared by
/// path components. Neither path is resolved, so a symlink ancestor is not
/// followed.
#[cfg(target_os = "linux")]
fn mount_under_in(root: &Path, mounts: &[PathBuf]) -> Option<PathBuf> {
    mounts
        .iter()
        .find(|mount| mount.as_path() != root && mount.starts_with(root))
        .cloned()
}

/// Removes the trash under `ws_root`, then `ws_root` itself if that left
/// it empty; never anything else (#260). Gone is fine.
fn clear_workspace_root(ws_root: &Path) -> io::Result<()> {
    crate::backend::fs_util::sweep_trash(ws_root)?;
    match std::fs::remove_dir(ws_root) {
        Ok(()) => Ok(()),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// Forgets the jj workspace `reef-<id>` on the repository thread with
/// `description` (`{id}` replaced), caused by `agent`, tolerating one that
/// is already gone. Returns the operation that forgot it, `None` if it was
/// gone.
pub(super) async fn forget_jj_workspace(
    handle: &RepoHandle,
    id: WorkspaceId,
    description: &str,
    agent: &str,
) -> Result<Option<String>, ManagerError> {
    let name = id.jj_workspace_name();
    let meta = op_meta(
        OpKind::ReleaseWorkspace,
        description.replace("{id}", &id.as_hex()),
        id,
        agent,
    );
    let forgotten = handle
        .call_async(move |head| {
            async move { head.repo.forget_workspace(&name, &meta).await }.boxed_local()
        })
        .await;
    match forgotten? {
        Ok(op_id) => Ok(Some(op_id.to_string())),
        Err(ForgetWorkspaceError::NoSuchWorkspace(_)) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Whether the jj workspace `reef-<id>` is in the repository's view at
/// head, read on the repository thread.
pub(super) async fn jj_workspace_exists(
    handle: &RepoHandle,
    id: WorkspaceId,
) -> Result<bool, ManagerError> {
    let name = id.jj_workspace_name();
    handle
        .call_async(move |head| {
            async move {
                head.refresh().await?;
                Ok::<_, ManagerError>(head.repo.has_workspace(&name))
            }
            .boxed_local()
        })
        .await?
}

/// Removes a workspace's working-copy state directory, tolerating one that
/// is already gone; other failures are logged.
pub(super) async fn remove_state_dir(state_dir: &Path) {
    let dir = state_dir.to_owned();
    let removed = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&dir)).await;
    match removed {
        Ok(Ok(())) => {}
        Ok(Err(error)) if error.kind() == io::ErrorKind::NotFound => {}
        Ok(Err(error)) => tracing::warn!(
            path = %state_dir.display(),
            %error,
            "cannot remove the working-copy state directory"
        ),
        Err(error) => tracing::warn!(%error, "removing the working-copy state directory failed"),
    }
}

/// The snapshot spec `record`'s workspace was created with: `reef.toml`
/// read again from its base tree, the tree it was created on (R1.19), so a
/// restart neither loses its excludes nor picks up a `reef.toml` edited
/// inside it. If the base tree cannot be read (GC can prune the tree of a
/// commit edited in place once the workspace has rewritten it), the
/// workspace's current commit is read instead: its `reef.toml` is at worst
/// one edited inside it, which beats snapshotting `target/` and store
/// mounts. If that fails too, the defaults. `Repo` logs each failure.
async fn base_spec(handle: &RepoHandle, record: &WorkspaceRecord) -> super::SnapshotSpec {
    if let Some(spec) = base_reef_spec(handle, record).await {
        return crate::spec::resolve(spec).snapshot;
    }
    tracing::error!(
        workspace_id = %record.id,
        "no reef.toml readable for the workspace; its snapshots use no excludes"
    );
    super::SnapshotSpec::default()
}

/// The `reef.toml` `record`'s workspace was created with, read as
/// [`base_spec`] reads it: `Some(None)` when that tree has none, `None`
/// when neither its base tree nor its commit can be read.
pub(crate) async fn base_reef_spec(
    handle: &RepoHandle,
    record: &WorkspaceRecord,
) -> Option<Option<reef_lib::spec::Spec>> {
    let key = record.base_tree_id.clone();
    let commit = record.commit_id.parse::<CommitIdHex>().ok();
    let read = handle
        .call_async(move |head| {
            async move {
                if let Ok(spec) = head.repo.spec_in_tree(&key).await {
                    return Some((spec, true));
                }
                let spec = head.repo.spec_at(&commit?).await.ok()?;
                Some((spec, false))
            }
            .boxed_local()
        })
        .await;
    match read {
        Ok(Some((spec, true))) => return Some(spec),
        Ok(Some((spec, false))) => {
            tracing::warn!(
                workspace_id = %record.id,
                tree_id = %record.base_tree_id,
                commit_id = %record.commit_id,
                "cannot read reef.toml from the workspace's base tree; using its current commit's"
            );
            return Some(spec);
        }
        Ok(None) => {}
        Err(error) => tracing::error!(
            workspace_id = %record.id,
            error = %ErrorChain(&error),
            "cannot read the workspace's reef.toml on the repository thread"
        ),
    }
    None
}

/// Makes a registered repository's state directory, `<state>/repos/<id>`,
/// at registration and at start (R3.02). The artifact store creates nothing
/// above `artifacts/`, so once `ForgetRepository` has removed the directory
/// an upload's append fails rather than recreate it. A failure is logged:
/// the steps that need the directory report their own.
pub(crate) async fn ensure_repo_dir(dir: &Path) {
    if let Err(error) = tokio::fs::create_dir_all(dir).await {
        tracing::warn!(
            path = %dir.display(),
            %error,
            "cannot make the repository's state directory"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use reef_lib::error::{Classify as _, ErrorKind};

    use super::*;
    use crate::config::Paths;

    /// #260: forgetting a repository clears trash and an empty directory
    /// under `~/.reef`, and nothing else.
    #[test]
    fn clear_workspace_root_removes_only_trash_and_an_empty_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("a3dda866");
        std::fs::create_dir_all(dir.join("x.trash-1/sub")).unwrap();
        std::fs::write(dir.join("x.trash-1/sub/file"), b"x").unwrap();
        std::fs::create_dir(dir.join("00000000000000dd")).unwrap();
        clear_workspace_root(&dir).unwrap();
        assert!(!dir.join("x.trash-1").exists());
        assert!(dir.join("00000000000000dd").is_dir());
        std::fs::remove_dir(dir.join("00000000000000dd")).unwrap();
        std::fs::create_dir(dir.join("y.trash-2")).unwrap();
        clear_workspace_root(&dir).unwrap();
        assert!(!dir.exists());
        clear_workspace_root(&dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn mounts_under_a_root_are_strictly_under_it() {
        let root = Path::new("/state/repos/a3dda866c7e8f343/ws/00000000000000aa");
        assert_eq!(
            mount_under_in(root, &[root.to_path_buf()]),
            None,
            "the root itself is the backend's mountpoint"
        );
        assert_eq!(
            mount_under_in(
                root,
                &[PathBuf::from(
                    "/state/repos/a3dda866c7e8f343/ws/00000000000000aab"
                )]
            ),
            None,
            "a sibling whose name shares the prefix is not under it"
        );
        let store = root.join("store");
        assert_eq!(
            mount_under_in(root, std::slice::from_ref(&store)),
            Some(store)
        );
        let deep = root.join("store/deep");
        assert_eq!(
            mount_under_in(root, std::slice::from_ref(&deep)),
            Some(deep)
        );
    }

    #[cfg(all(target_os = "linux", feature = "privileged-tests"))]
    #[test]
    fn overlay_store_mount_under_a_root_is_detected() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let source = tmp.path().join("source");
        let store = root.join("store");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::create_dir_all(&source).unwrap();
        if !nix::unistd::geteuid().is_root() {
            return;
        }
        nix::mount::mount(
            Some(source.as_path()),
            store.as_path(),
            None::<&str>,
            nix::mount::MsFlags::MS_BIND,
            None::<&str>,
        )
        .unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let found = mount_under(&root);
        nix::mount::umount2(store.as_path(), nix::mount::MntFlags::MNT_DETACH).unwrap();
        assert_eq!(found, Some(root.join("store")));
    }

    fn manager(state: &Path) -> Arc<Manager> {
        let config = Config::with_defaults(Paths::in_state_dir(state).unwrap());
        let settings = config.jj_settings().unwrap();
        Manager::new(
            config,
            Arc::new(Db::open_in_memory().unwrap()),
            Arc::new(RepoRegistry::new()),
            settings,
        )
    }

    #[tokio::test]
    async fn forget_waits_for_creates_in_flight() {
        let tmp = tempfile::tempdir().unwrap();
        let manager = manager(tmp.path());
        let repo = RepoId::generate();
        // What a create holds from before it reads the repository's row
        // until it has written its own.
        let lock = manager.repo_lock(repo);
        let create = lock.read().await;

        let forgetting = crate::old_ids::spawn({
            let manager = Arc::clone(&manager);
            async move { manager.forget_repository(repo).await }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!forgetting.is_finished(), "forget waits for the create");
        drop(create);
        let error = forgetting.await.unwrap().unwrap_err();
        assert_eq!(
            error.kind(),
            ErrorKind::NotFound,
            "then runs (no such repository here)"
        );
    }
}
