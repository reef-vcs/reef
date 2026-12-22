//! Shared stores in workspaces (R1.20): which stores a create mounts and
//! how, unmounting them before tear-down, finding them again at daemon
//! start, and checking each snapshot's lockfiles against the ones the
//! stores were chosen by.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, PoisonError};

use futures::FutureExt as _;
use reef_lib::error::ErrorChain;
use reef_lib::jj::CommitIdHex;
use reef_lib::jj::revset::{self, RevsetScope};
use reef_lib::jj::spec::ReadFileError;
use reef_lib::spec::StoreSpec;

use super::{CreateSpec, Manager, ManagerError, MissingStore, MissingStores, WorkspaceEntry};
use crate::backend::BackendKind;
use crate::model::{Attention, RepoId, WorkspaceId, WorkspaceRecord};
use crate::repo::RepoHandle;
use crate::snapshot::SnapshotOutcome;
use crate::store::{MountedStore, StoreError, StoreKey, StoreManager, StoreRequest, hash_lockfile};

/// One `[[store]]` of a spec, resolved against a tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StoreTarget {
    /// The store and its lockfile's hash in the tree.
    pub key: StoreKey,
    /// Where it mounts, repository-root relative.
    pub mount: String,
    /// Its lockfile, repository-root relative.
    pub lockfile: String,
    /// The lockfile's blob id in the tree.
    pub lockfile_id: String,
}

/// Where the spec and lockfiles are read from.
#[derive(Clone, Copy, Debug)]
pub(crate) enum TreeAt<'a> {
    /// A commit.
    Commit(&'a CommitIdHex),
    /// A base cache key: a workspace's base tree.
    Tree(&'a str),
}

/// Each of `stores` (a spec's `[[store]]`s), with its lockfile read from
/// the tree and hashed. Runs on the repository thread. A lockfile
/// `reef.toml` names is in the tree (`Repo::spec_at` checks), so a missing
/// one here is a tree the spec was not read from.
pub(crate) async fn store_targets(
    repo: &reef_lib::jj::Repo,
    stores: &[StoreSpec],
    at: TreeAt<'_>,
) -> Result<Vec<StoreTarget>, ManagerError> {
    let mut targets = Vec::with_capacity(stores.len());
    for store in stores {
        let path = store.lockfile_path();
        let blob = match at {
            TreeAt::Commit(commit) => repo.file_blob_at(commit, path).await?,
            TreeAt::Tree(key) => repo.file_blob_in_tree(key, path).await?,
        };
        let Some(blob) = blob else {
            return Err(reef_lib::spec::SpecError::LockfileMissing {
                name: store.name.clone(),
                lockfile: store.lockfile.clone(),
            }
            .into());
        };
        targets.push(StoreTarget {
            key: StoreKey {
                name: store.name.clone(),
                lockfile_hash: hash_lockfile(&blob.bytes),
            },
            mount: store.mount.clone(),
            lockfile: store.lockfile.clone(),
            lockfile_id: blob.id,
        });
    }
    Ok(targets)
}

/// The blob id of each of `lockfiles` in `commit`'s tree, for comparing
/// with the lockfile id a store was chosen by. A path that is not a valid
/// repository path (validated when the spec was parsed), not in the tree,
/// or holding something other than a regular file (a symlink, directory,
/// submodule, or conflict) is `None`: it is not the lockfile a store was
/// chosen by. A commit or tree that cannot be read is an error. Runs on the
/// repository thread.
async fn lockfile_ids_at(
    repo: &reef_lib::jj::Repo,
    commit: &CommitIdHex,
    lockfiles: &[String],
) -> Result<Vec<Option<String>>, ManagerError> {
    let mut ids = Vec::with_capacity(lockfiles.len());
    for lockfile in lockfiles {
        let Ok(path) = reef_lib::jj::RepoPath::from_internal_string(lockfile) else {
            ids.push(None);
            continue;
        };
        match repo.file_id_at(commit, path).await {
            Ok(id) => ids.push(id),
            Err(ReadFileError::NotAFile { .. }) => ids.push(None),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(ids)
}

/// The stores a workspace had mounted at load: the targets of its base
/// tree's spec (or, failing that, its working-copy commit's), and the blob
/// ids of their lockfiles in the working-copy commit when it has any
/// stores. A lockfile path that is not a regular file has no id, so that
/// store alone does not match; a failed parse of the commit id or a commit
/// or tree read failure is logged and leaves the ids `None`, so the caller
/// falls back to the workspace's mark. Runs on the repository thread.
async fn load_targets(
    repo: &reef_lib::jj::Repo,
    key: &str,
    commit: Option<&CommitIdHex>,
    workspace_id: WorkspaceId,
    commit_id: &str,
) -> Result<(Vec<StoreTarget>, Option<Vec<Option<String>>>), ManagerError> {
    let targets = if let Ok(Some(spec)) = repo.spec_in_tree(key).await {
        store_targets(repo, &spec.stores, TreeAt::Tree(key)).await?
    } else {
        let Some(commit) = commit else {
            return Ok((Vec::new(), None));
        };
        match repo.spec_at(commit).await? {
            Some(spec) => store_targets(repo, &spec.stores, TreeAt::Commit(commit)).await?,
            None => Vec::new(),
        }
    };
    if targets.is_empty() {
        return Ok((targets, None));
    }
    let Some(commit) = commit else {
        tracing::warn!(
            workspace_id = %workspace_id,
            commit_id = %commit_id,
            "cannot parse the workspace's commit id; taking its stores' verified state from its mark"
        );
        return Ok((targets, None));
    };
    let lockfiles: Vec<String> = targets
        .iter()
        .map(|target| target.lockfile.clone())
        .collect();
    let ids = match lockfile_ids_at(repo, commit, &lockfiles).await {
        Ok(ids) => Some(ids),
        Err(error) => {
            tracing::warn!(
                workspace_id = %workspace_id,
                error = %ErrorChain(&error),
                "cannot check the workspace's lockfiles; taking their verified state from its mark"
            );
            None
        }
    };
    Ok((targets, ids))
}

/// What [`Manager::load_stores`] found at daemon start: the stores mounted
/// again, the commit their lockfiles were checked at, and the workspace's
/// mark change the check calls for (#645).
pub(super) struct LoadedStores {
    /// The stores mounted again, in target order.
    pub stores: Vec<MountedStore>,
    /// The row's commit when the lockfile ids were read there and a store
    /// mounted again, else `None`.
    pub checked: Option<CommitIdHex>,
    /// The workspace's mark change the check calls for.
    pub attention: MarkChange,
}

/// What a store check does to a workspace's attention mark (#645).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MarkChange {
    /// Leave the workspace's mark as it is.
    Keep,
    /// Set the mark to `Attention`, or clear it when `None`.
    Write(Option<Attention>),
}

/// The `store-hash-mismatch` mark rule shared by the snapshot check and
/// the restart check (#645).
fn mark_after_store_check(current: Option<Attention>, mismatched: bool) -> MarkChange {
    if mismatched {
        // A mark that says more (divergent, a failed final snapshot, an
        // overlay problem, a store left out) stays; a watch failure yields.
        if matches!(current, None | Some(Attention::WatchFailed)) {
            MarkChange::Write(Some(Attention::StoreHashMismatch))
        } else {
            MarkChange::Keep
        }
    } else if current == Some(Attention::StoreHashMismatch) {
        MarkChange::Write(None)
    } else {
        MarkChange::Keep
    }
}

/// What a create or a move does about stores: the ones to mount, and
/// whether one was skipped as missing.
#[derive(Debug, Default)]
pub(super) struct StorePlan {
    pub mount: Vec<StoreTarget>,
    pub missing: Vec<MissingStore>,
}

/// What mounting the planned stores did: the stores that mounted, and the
/// ones that failed with their errors. A store left out because the
/// workspace has its own files at its mount path is in neither.
#[derive(Debug)]
pub(super) struct StoreMounts {
    /// The stores that mounted, in plan order.
    pub mounted: Vec<MountedStore>,
    /// The stores that failed, in plan order, with their errors.
    pub failed: Vec<(StoreTarget, StoreError)>,
}

/// What mounting the planned stores does when one fails to mount.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MountFailure {
    /// Unmount the ones already mounted and return the first error.
    AllOrNothing,
    /// Return every failure beside the stores that mounted.
    KeepOthers,
}

/// How [`Manager::plan_stores`] treats a store with no sealed build.
#[derive(Clone, Copy, Debug)]
pub(super) struct StoreRules<'a> {
    /// The repository, for the error's advice.
    pub repo: RepoId,
    /// Which request this is, for the error's advice.
    pub request: StoreRequest,
    /// Fail, or leave the store out.
    pub missing: MissingStores,
    /// A store left out without counting as missing.
    pub skip: Option<&'a str>,
}

impl CreateSpec {
    /// This create's [`StoreRules`].
    pub(super) fn store_rules(&self) -> StoreRules<'_> {
        StoreRules {
            repo: self.repo,
            request: StoreRequest::Create,
            missing: self.missing_stores,
            skip: self.skip_store.as_deref(),
        }
    }
}

impl Manager {
    /// The daemon's stores.
    pub fn stores(&self) -> &Arc<StoreManager> {
        &self.stores
    }

    /// How many loaded workspaces mount each store.
    pub fn stores_in_use(&self) -> HashMap<StoreKey, u32> {
        let mut counts: HashMap<StoreKey, u32> = HashMap::new();
        for entry in self.read_entries().values() {
            let stores = entry.stores.lock().unwrap_or_else(PoisonError::into_inner);
            for store in &stores.stores {
                *counts.entry(store.key.clone()).or_default() += 1;
            }
        }
        counts
    }

    /// Which of `targets` (the stores of the commit `commit`) a create or
    /// a move mounts: each needs a sealed store, else
    /// [`StoreError::Missing`] unless `rules.missing` is `Skip`.
    /// `rules.skip` (a store build's own store) is left out without
    /// counting as missing. A create other than a store build's scratch
    /// create may later leave out a planned store whose mount the tree
    /// blocks, with `built: true` (#639).
    pub(super) fn plan_stores(
        &self,
        targets: &[StoreTarget],
        rules: &StoreRules<'_>,
        commit: &CommitIdHex,
    ) -> Result<StorePlan, ManagerError> {
        let mut plan = StorePlan::default();
        for target in targets {
            if rules.skip == Some(target.key.name.as_str()) {
                continue;
            }
            if self.stores.sealed(&target.key, &target.mount)?.is_some() {
                plan.mount.push(target.clone());
                continue;
            }
            match rules.missing {
                MissingStores::Fail => {
                    return Err(StoreError::Missing {
                        name: target.key.name.clone(),
                        hash: target.key.lockfile_hash.clone(),
                        repo: rules.repo,
                        commit: commit.to_string(),
                        request: rules.request,
                    }
                    .into());
                }
                MissingStores::Skip => {
                    tracing::warn!(
                        store = %target.key.name,
                        lockfile_hash = %target.key.lockfile_hash,
                        "store has no build; creating the workspace without it"
                    );
                    plan.missing.push(MissingStore {
                        key: target.key.clone(),
                        mount: target.mount.clone(),
                        commit: commit.clone(),
                        built: false,
                    });
                }
            }
        }
        Ok(plan)
    }

    /// The stores `entry`'s working-copy commit declares that it does not
    /// have mounted, each with whether it has a sealed build now (#602).
    /// Each names the commit's parent while that has the same lockfile, as
    /// `ws create` did, so the agent's unfinished tree builds no shared
    /// store. A failure to read the commit's stores is logged and means
    /// none; a failed build lookup reads as no build.
    pub async fn unmounted_stores(&self, entry: &Arc<WorkspaceEntry>) -> Vec<MissingStore> {
        let id = entry.paths.id;
        let Ok(at) = entry.record().commit_id.parse::<CommitIdHex>() else {
            return Vec::new();
        };
        let read = entry
            .repo
            .call_async(move |head| {
                async move {
                    let Some(spec) = head.repo.spec_at(&at).await? else {
                        return Ok(Vec::new());
                    };
                    let targets =
                        store_targets(&head.repo, &spec.stores, TreeAt::Commit(&at)).await?;
                    let parent = match head.repo.commit_parents(&at).await?.as_slice() {
                        [parent] => store_targets(&head.repo, &spec.stores, TreeAt::Commit(parent))
                            .await
                            .ok()
                            .map(|same| (parent.clone(), same)),
                        _ => None,
                    };
                    Ok::<_, ManagerError>(
                        targets
                            .into_iter()
                            .map(|target| {
                                let commit = match &parent {
                                    Some((parent, there)) if there.contains(&target) => {
                                        parent.clone()
                                    }
                                    _ => at.clone(),
                                };
                                (target, commit)
                            })
                            .collect::<Vec<_>>(),
                    )
                }
                .boxed_local()
            })
            .await;
        let targets = match read {
            Ok(Ok(targets)) => targets,
            Ok(Err(error)) => {
                tracing::warn!(workspace_id = %id, error = %ErrorChain(&error), "cannot read the workspace's stores");
                return Vec::new();
            }
            Err(error) => {
                tracing::warn!(workspace_id = %id, error = %ErrorChain(&error), "cannot read the workspace's stores");
                return Vec::new();
            }
        };
        let mounted = entry.stores();
        targets
            .into_iter()
            .filter(|(target, _)| !mounted.iter().any(|store| store.mount == target.mount))
            .map(|(target, commit)| MissingStore {
                built: matches!(self.stores.sealed(&target.key, &target.mount), Ok(Some(_))),
                key: target.key,
                mount: target.mount,
                commit,
            })
            .collect()
    }

    /// Mounts the planned stores into the materialized workspace at
    /// `root`, on the blocking pool, all or nothing. A store whose mount
    /// path is one of `own` (the workspace's own files, which a move found
    /// there) and still holds something is left out. On any other failure
    /// the ones already mounted are unmounted again and the error is
    /// returned. A create and a move mount each store on its own with
    /// [`Manager::mount_stores_each`]; this is the move rollback's remount.
    pub(super) async fn mount_stores(
        &self,
        plan: &[StoreTarget],
        root: &Path,
        backend: BackendKind,
        own: &[String],
    ) -> Result<Vec<MountedStore>, ManagerError> {
        let outcomes = self
            .mount_stores_with(plan, root, backend, own, MountFailure::AllOrNothing)
            .await?;
        match outcomes.failed.into_iter().next() {
            Some((_, error)) => Err(error.into()),
            None => Ok(outcomes.mounted),
        }
    }

    /// Mounts each planned store into the materialized workspace at `root`
    /// on its own, on the blocking pool: one that fails is returned in the
    /// report's `failed` list with its error, and the others still mount.
    /// A store whose mount path is one of `own` (the workspace's own
    /// files, which a move found there) and still holds something is left
    /// out without counting as failed. A create decides which failures to
    /// keep (`StoreError::blocked_by_tree` under `MissingStores::Skip`,
    /// except a store build's scratch create) and a move keeps every one,
    /// each logging its own error.
    pub(super) async fn mount_stores_each(
        &self,
        plan: &[StoreTarget],
        root: &Path,
        backend: BackendKind,
        own: &[String],
    ) -> Result<StoreMounts, ManagerError> {
        self.mount_stores_with(plan, root, backend, own, MountFailure::KeepOthers)
            .await
    }

    async fn mount_stores_with(
        &self,
        plan: &[StoreTarget],
        root: &Path,
        backend: BackendKind,
        own: &[String],
        failure: MountFailure,
    ) -> Result<StoreMounts, ManagerError> {
        if plan.is_empty() {
            return Ok(StoreMounts {
                mounted: Vec::new(),
                failed: Vec::new(),
            });
        }
        let stores = Arc::clone(&self.stores);
        let plan = plan.to_vec();
        let root = root.to_owned();
        let own = own.to_vec();
        // FUSE overlays cannot host bind mounts (ADR 0022).
        let bind_allowed = backend != BackendKind::FuseOverlayfs;
        Ok(tokio::task::spawn_blocking(move || {
            let mut mounted: Vec<MountedStore> = Vec::with_capacity(plan.len());
            let mut failed = Vec::new();
            for target in plan {
                match stores.mount(&target.key, &root, &target.mount, bind_allowed) {
                    Ok(mode) => mounted.push(MountedStore {
                        key: target.key,
                        mount: target.mount,
                        lockfile: target.lockfile,
                        mode,
                        lockfile_id: target.lockfile_id,
                        verified: true,
                    }),
                    Err(StoreError::MountExists { mount }) if own.contains(&mount) => {
                        tracing::warn!(
                            store = %target.key.name,
                            %mount,
                            "the workspace has its own files at the store's mount path; leaving them, without the store"
                        );
                    }
                    Err(error) => match failure {
                        MountFailure::AllOrNothing => {
                            unmount_all(&stores, &root, &mounted);
                            return StoreMounts {
                                mounted: Vec::new(),
                                failed: vec![(target, error)],
                            };
                        }
                        MountFailure::KeepOthers => failed.push((target, error)),
                    },
                }
            }
            StoreMounts { mounted, failed }
        })
        .await?)
    }

    /// Unmounts every store mounted in `entry`, before its tear-down, and
    /// returns the mount paths it could not take out. Failures are logged
    /// and added to `details`; the tear-down still runs (it cannot remove a
    /// read-only bind mount's contents, so the store survives either way).
    pub(super) async fn unmount_stores(
        &self,
        entry: &Arc<WorkspaceEntry>,
        details: &mut Vec<String>,
    ) -> Vec<String> {
        let mounted = {
            let mut stores = entry.stores.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut *stores).stores
        };
        if mounted.is_empty() {
            return Vec::new();
        }
        let all: Vec<String> = mounted.iter().map(|store| store.mount.clone()).collect();
        let stores = Arc::clone(&self.stores);
        let root = entry.paths.root.clone();
        match tokio::task::spawn_blocking(move || unmount_all(&stores, &root, &mounted)).await {
            Ok(failures) => failures
                .into_iter()
                .map(|(mount, detail)| {
                    details.push(detail);
                    mount
                })
                .collect(),
            Err(error) => {
                details.push(format!("unmount task failed: {error}"));
                all
            }
        }
    }

    /// At daemon start: the stores `record`'s workspace has mounted, from
    /// the `reef.toml` and lockfiles of the tree it was created on (or,
    /// failing that, its current commit, as for its snapshot spec), with a
    /// bind mount a reboot dropped mounted again. A store not at its mount
    /// path is not mounted. Failures are logged; they mean no stores. Each
    /// mounted store is `verified` when its lockfile in the working-copy
    /// commit is still the one it was chosen by; a lockfile path that is no
    /// regular file is not verified on its own. When the lockfile ids at
    /// the row's commit were read and at least one store mounted again,
    /// that is a check at that commit: it records the checked commit and
    /// the mark rule's change, if any (#645). When a commit or tree cannot
    /// be read, or no store mounted again, the workspace's
    /// `store-hash-mismatch` mark decides each store and no checked commit
    /// is recorded, so the first snapshot checks (#610, #645).
    pub(super) async fn load_stores(
        &self,
        handle: &RepoHandle,
        record: &WorkspaceRecord,
    ) -> LoadedStores {
        let empty = LoadedStores {
            stores: Vec::new(),
            checked: None,
            attention: MarkChange::Keep,
        };
        let key = record.base_tree_id.clone();
        let commit = record.commit_id.parse::<CommitIdHex>().ok();
        let checked = commit.clone();
        let commit_id = record.commit_id.clone();
        let id = record.id;
        let read = handle
            .call_async(move |head| {
                async move { load_targets(&head.repo, &key, commit.as_ref(), id, &commit_id).await }
                    .boxed_local()
            })
            .await;
        let (targets, ids) = match read {
            Ok(Ok(read)) => read,
            Ok(Err(error)) => {
                tracing::error!(workspace_id = %record.id, error = %ErrorChain(&error), "cannot read the workspace's stores");
                return empty;
            }
            Err(error) => {
                tracing::error!(workspace_id = %record.id, error = %ErrorChain(&error), "cannot read the workspace's stores");
                return empty;
            }
        };
        if targets.is_empty() {
            return empty;
        }
        let ids_read = ids.is_some();
        let stores = Arc::clone(&self.stores);
        let root = record.path.clone();
        let mark_verified = record.attention != Some(Attention::StoreHashMismatch);
        let targets: Vec<(StoreTarget, bool)> = targets
            .into_iter()
            .enumerate()
            .map(|(index, target)| {
                let verified = match &ids {
                    Some(ids) => {
                        ids.get(index).and_then(Option::as_deref)
                            == Some(target.lockfile_id.as_str())
                    }
                    None => mark_verified,
                };
                (target, verified)
            })
            .collect();
        let bind_allowed = record.backend != BackendKind::FuseOverlayfs.as_str();
        let found = tokio::task::spawn_blocking(move || {
            let mut mounted = Vec::new();
            for (target, verified) in targets {
                match stores.remount(&target.key, &root, &target.mount, bind_allowed) {
                    Ok(Some(mode)) => mounted.push(MountedStore {
                        key: target.key,
                        mount: target.mount,
                        lockfile: target.lockfile,
                        mode,
                        lockfile_id: target.lockfile_id,
                        verified,
                    }),
                    Ok(None) => tracing::info!(
                        workspace_id = %id,
                        store = %target.key.name,
                        "store is not mounted in the workspace"
                    ),
                    Err(error) => tracing::error!(
                        workspace_id = %id,
                        store = %target.key.name,
                        error = %ErrorChain(&error),
                        "cannot mount the store again"
                    ),
                }
            }
            mounted
        })
        .await;
        let stores = found.unwrap_or_else(|error| {
            tracing::error!(workspace_id = %record.id, %error, "the store mount task failed");
            Vec::new()
        });
        // As in the snapshot check, no mounted store means nothing was
        // checked: keep the row's mark and let the first snapshot check.
        if stores.is_empty() || !ids_read {
            return LoadedStores {
                stores,
                checked: None,
                attention: MarkChange::Keep,
            };
        }
        let mismatched = stores.iter().any(|store| !store.verified);
        LoadedStores {
            stores,
            checked,
            attention: mark_after_store_check(record.attention, mismatched),
        }
    }

    /// Applies `change`, the restart store check's mark change, to
    /// `record`'s row, logging a failed write; the restore goes on with
    /// the old mark. Returns whether the row's mark is up to date, false
    /// after a failed write so the first snapshot checks again (#645).
    pub(super) fn apply_restart_attention(
        &self,
        record: &mut WorkspaceRecord,
        change: MarkChange,
    ) -> bool {
        let MarkChange::Write(attention) = change else {
            return true;
        };
        match self.db.set_workspace_attention(record.id, attention, None) {
            Ok(()) => {
                record.attention = attention;
                true
            }
            Err(error) => {
                tracing::error!(
                    workspace_id = %record.id,
                    error = %ErrorChain(&error),
                    "cannot mark the workspace"
                );
                false
            }
        }
    }

    /// After a snapshot whose working-copy commit is `outcome.commit_id`:
    /// compares each mounted store's lockfile in that commit with the one
    /// the store was chosen by, by blob id (no rehash), unless the stores
    /// were already checked at that commit. A lockfile path that is no
    /// regular file has no id and differs. A difference marks the workspace
    /// `store-hash-mismatch` and logs a warning; the mount stays. When every
    /// lockfile matches again, the mark is cleared. A failed read or mark
    /// write records no check, so the next snapshot tries again. Failures
    /// are logged.
    pub(super) async fn verify_stores(
        &self,
        entry: &Arc<WorkspaceEntry>,
        outcome: &SnapshotOutcome,
    ) {
        let (mounted, checked) = {
            let stores = entry.stores.lock().unwrap_or_else(PoisonError::into_inner);
            (stores.stores.clone(), stores.checked.clone())
        };
        if checked.as_ref() == Some(&outcome.commit_id) {
            return;
        }
        if mounted.is_empty() {
            return;
        }
        let id = entry.paths.id;
        let commit = outcome.commit_id.clone();
        let checked_commit = commit.clone();
        let lockfiles: Vec<String> = mounted.iter().map(|store| store.lockfile.clone()).collect();
        let read = entry
            .repo
            .call_async(move |head| {
                async move { lockfile_ids_at(&head.repo, &commit, &lockfiles).await }.boxed_local()
            })
            .await;
        let ids = match read {
            Ok(Ok(ids)) => ids,
            Ok(Err(error)) => {
                tracing::warn!(workspace_id = %id, error = %ErrorChain(&error), "cannot check the workspace's lockfiles");
                return;
            }
            Err(error) => {
                tracing::warn!(workspace_id = %id, error = %ErrorChain(&error), "cannot check the workspace's lockfiles");
                return;
            }
        };
        let mut mismatched = Vec::new();
        {
            let mut stores = entry.stores.lock().unwrap_or_else(PoisonError::into_inner);
            let same_list = stores.stores.len() == mounted.len()
                && stores.stores.iter().zip(&mounted).all(|(now, read)| {
                    now.key == read.key
                        && now.lockfile == read.lockfile
                        && now.lockfile_id == read.lockfile_id
                });
            if !same_list {
                return;
            }
            for (store, now) in stores.stores.iter_mut().zip(&ids) {
                let verified = now.as_deref() == Some(store.lockfile_id.as_str());
                if !verified {
                    mismatched.push(store.key.name.clone());
                }
                store.verified = verified;
            }
            stores.checked = Some(checked_commit);
        }
        let current = entry.record().attention;
        for name in &mismatched {
            tracing::warn!(
                workspace_id = %id,
                store = %name,
                commit_id = %outcome.commit_id,
                "the workspace's lockfile no longer matches its mounted store; it needs a store build for the new lockfile and a ws move to remount"
            );
        }
        let MarkChange::Write(attention) = mark_after_store_check(current, !mismatched.is_empty())
        else {
            return;
        };
        if !self.set_store_attention(entry, attention) {
            // The mark never reached the row: forget this check unless a
            // newer one has already recorded its own commit (#650).
            let mut stores = entry.stores.lock().unwrap_or_else(PoisonError::into_inner);
            if stores.checked.as_ref() == Some(&outcome.commit_id) {
                stores.checked = None;
            }
        }
    }

    /// Sets the workspace's mark to `attention`, or clears it when `None`,
    /// updating the loaded entry, and logs a failed write. Returns whether
    /// the row's mark is up to date, false after a failed write so the
    /// snapshot check is forgotten and the next snapshot checks again
    /// (#650).
    fn set_store_attention(&self, entry: &WorkspaceEntry, attention: Option<Attention>) -> bool {
        let id = entry.paths.id;
        match self.db.set_workspace_attention(id, attention, None) {
            Ok(()) => {
                entry.set_attention(attention);
                true
            }
            Err(error) => {
                tracing::error!(workspace_id = %id, error = %ErrorChain(&error), "cannot mark the workspace");
                false
            }
        }
    }

    /// The stores the default start revision of `handle`'s repository
    /// (`create::default_start`, R1.31) declares, with its lockfiles'
    /// hashes: what GC keeps besides the stores in use.
    pub(crate) async fn default_store_keys(
        &self,
        handle: &RepoHandle,
    ) -> Result<Vec<StoreKey>, ManagerError> {
        handle
            .call_async(move |head| {
                async move {
                    // The default start's bookmarks may have moved on the
                    // root since the thread last reloaded.
                    let import = super::create::import_meta(None, None);
                    super::create::refresh_for_resolve(head, &import).await?;
                    let commit = super::create::default_start(&head.repo)?.commit;
                    head.repo
                        .check_tree_names(&commit, &mut head.checked_trees)
                        .await?;
                    let Some(spec) = head.repo.spec_at(&commit).await? else {
                        return Ok(Vec::new());
                    };
                    let targets =
                        store_targets(&head.repo, &spec.stores, TreeAt::Commit(&commit)).await?;
                    Ok::<_, ManagerError>(targets.into_iter().map(|target| target.key).collect())
                }
                .boxed_local()
            })
            .await?
    }
}

impl Manager {
    /// What a store build of `name` in `repo` builds: the commit `rev`
    /// resolves to (default: a workspace's default start, R1.31), the
    /// store's `[[store]]` in that commit's
    /// `reef.toml`, and its lockfile hashed there.
    /// [`StoreError::NotDeclared`] if the spec has no such store. A ref
    /// import first records `agent`, else the build's owner.
    pub(crate) async fn resolve_store(
        &self,
        repo: RepoId,
        rev: Option<String>,
        name: String,
        agent: Option<String>,
    ) -> Result<(CommitIdHex, StoreSpec, StoreTarget), ManagerError> {
        let handle = self.handle(repo)?;
        let agent = agent.unwrap_or_else(|| crate::store::build::BUILD_OWNER.to_owned());
        let import = super::create::import_meta(None, Some(&agent));
        handle
            .call_async(move |head| {
                async move {
                    super::create::refresh_for_resolve(head, &import).await?;
                    let commit = match rev {
                        Some(text) => {
                            let scope = RevsetScope {
                                workspace: None,
                                user_email: head.settings.user_email(),
                                root: &head.root,
                            };
                            revset::resolve_revision(head.repo.head(), &text, &scope)
                                .await?
                                .commit_id
                        }
                        None => super::create::default_start(&head.repo)?.commit,
                    };
                    head.repo
                        .check_tree_names(&commit, &mut head.checked_trees)
                        .await?;
                    let spec = head.repo.spec_at(&commit).await?;
                    let Some(store) = spec.as_ref().and_then(|spec| spec.store(&name)).cloned()
                    else {
                        return Err(StoreError::NotDeclared {
                            name,
                            commit: commit.to_string(),
                        }
                        .into());
                    };
                    let mut targets = store_targets(
                        &head.repo,
                        std::slice::from_ref(&store),
                        TreeAt::Commit(&commit),
                    )
                    .await?;
                    let target = targets.remove(0);
                    Ok::<_, ManagerError>((commit, store, target))
                }
                .boxed_local()
            })
            .await?
    }
}

/// Unmounts `mounted` from the workspace at `root`, logging failures;
/// returns each failed mount path with its `reclaims` detail line.
fn unmount_all(
    stores: &StoreManager,
    root: &Path,
    mounted: &[MountedStore],
) -> Vec<(String, String)> {
    let mut failures = Vec::new();
    for store in mounted {
        if let Err(error) = stores.unmount(root, &store.mount, store.mode) {
            let message = ErrorChain(&error).to_string();
            tracing::error!(
                store = %store.key.name,
                mount = %store.mount,
                mode = store.mode.as_str(),
                error = %message,
                "cannot unmount the store"
            );
            failures.push((
                store.mount.clone(),
                format!("unmount store {} failed: {message}", store.key.name),
            ));
        }
    }
    failures
}

#[cfg(test)]
mod tests {
    use super::{MarkChange, mark_after_store_check};
    use crate::model::Attention;

    /// Pins the `store-hash-mismatch` mark rule over every mark: a mismatch
    /// writes the mark over no mark or a watch failure and leaves every other
    /// mark alone; matching stores clear only `store-hash-mismatch` (#650).
    #[test]
    fn mark_after_store_check_pins_the_mark_rule() {
        for &current in Attention::ALL {
            let mismatched = match current {
                Attention::WatchFailed => MarkChange::Write(Some(Attention::StoreHashMismatch)),
                Attention::Divergent
                | Attention::StaleRecovered
                | Attention::FinalSnapshotFailed
                | Attention::StoreHashMismatch
                | Attention::StoreMissing
                | Attention::UpperMissing
                | Attention::MountFailed => MarkChange::Keep,
            };
            assert_eq!(
                mark_after_store_check(Some(current), true),
                mismatched,
                "mismatched with {current:?}"
            );
            let matched = if current == Attention::StoreHashMismatch {
                MarkChange::Write(None)
            } else {
                MarkChange::Keep
            };
            assert_eq!(
                mark_after_store_check(Some(current), false),
                matched,
                "matching with {current:?}"
            );
        }
        assert_eq!(
            mark_after_store_check(None, true),
            MarkChange::Write(Some(Attention::StoreHashMismatch))
        );
        assert_eq!(mark_after_store_check(None, false), MarkChange::Keep);
    }
}
