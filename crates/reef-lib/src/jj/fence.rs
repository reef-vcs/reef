//! Where a Reef-backend repository keeps jj's other stores (ADR 0128, amendments of
//! 2026-12-29): jj's own stores, in other directories and under other store types.
//!
//! Migration renames a Reef repository over `.jj/repo`, and undo renames git's back. A
//! process that loaded the one that moved away still works by path. Its publish would add a
//! head whose parent is not in the op store, its `gc` would delete the operations it did
//! not list as reachable, its index link for the root operation, which both repositories
//! have, would stop the other from opening, and its write of the workspace map would replace
//! the other's. In a directory of its own, none of this reaches the other repository. What a
//! `jj` process can still write into a Reef repository is git's index directories and an
//! empty `workspace_store/index`, neither of which Reef reads, and jj's store name over
//! `workspace_store/type`, which `store_factories` answers with Reef's map. A Reef process
//! that outlives an undo can still write a pack into the git repository (#742).

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use jj_lib::backend::{BackendInitError, BackendLoadError};
use jj_lib::default_index::DefaultIndexStore;
use jj_lib::file_util::IoResultExt as _;
use jj_lib::index::{MutableIndex, ReadonlyIndex};
use jj_lib::index_store::{IndexStore, IndexStoreResult};
use jj_lib::object_id::{HexPrefix, PrefixResolution};
use jj_lib::op_heads_store::{OpHeadsStore, OpHeadsStoreError, OpHeadsStoreLock};
use jj_lib::op_store::{
    OpStore, OpStoreResult, Operation, OperationId, RootOperationData, View, ViewId,
};
use jj_lib::operation::Operation as LoadedOperation;
use jj_lib::ref_name::WorkspaceName;
use jj_lib::simple_op_heads_store::SimpleOpHeadsStore;
use jj_lib::simple_op_store::SimpleOpStore;
use jj_lib::simple_workspace_store::SimpleWorkspaceStore;
use jj_lib::store::Store;
use jj_lib::workspace_store::{WorkspaceStore, WorkspaceStoreError};

/// The operation store directory of the `.jj/repo` at `repo_path`, relative to it, as its
/// `op_store/type` names it.
///
/// # Errors
///
/// The type file cannot be read, or names a store Reef does not know.
pub fn op_store_dir(repo_path: &Path) -> io::Result<&'static str> {
    of_type(repo_path, "op_store/type", op_store_dir_of)
}

/// The directory holding the operation heads, and jj's lock on them, of the `.jj/repo` at
/// `repo_path`, relative to it, as its `op_heads/type` names it.
///
/// # Errors
///
/// The type file cannot be read, or names a store Reef does not know.
pub fn op_heads_dir(repo_path: &Path) -> io::Result<&'static str> {
    of_type(repo_path, "op_heads/type", |kind| match kind {
        SimpleOpHeadsStore::NAME => Some("op_heads/heads"),
        ReefOpHeadsStore::NAME => Some("op_heads/reef/heads"),
        _ => None,
    })
}

/// The index directory of the `.jj/repo` at `repo_path`, relative to it, as its
/// `index/type` names it.
///
/// # Errors
///
/// The type file cannot be read, or names a store Reef does not know.
pub fn index_dir(repo_path: &Path) -> io::Result<&'static str> {
    of_type(repo_path, "index/type", |kind| match kind {
        DefaultIndexStore::NAME => Some("index"),
        ReefIndexStore::NAME => Some("index/reef"),
        _ => None,
    })
}

/// jj's index store behind `store`, whichever directory it is in.
pub fn default_index_store(store: &dyn IndexStore) -> Option<&DefaultIndexStore> {
    store
        .downcast_ref::<ReefIndexStore>()
        .map(|reef| &reef.0)
        .or_else(|| store.downcast_ref::<DefaultIndexStore>())
}

/// The operation store directory of the store type `kind`, if Reef knows it.
pub(crate) fn op_store_dir_of(kind: &str) -> Option<&'static str> {
    // A git repository, and a Reef one made before the amendment, use jj's directories.
    match kind {
        SimpleOpStore::NAME => Some("op_store"),
        ReefOpStore::NAME => Some("op_store/reef"),
        _ => None,
    }
}

/// Reads a store's `type` file as jj's loader does and maps it to the store's directory.
fn of_type(
    repo_path: &Path,
    file: &str,
    dir: impl FnOnce(&str) -> Option<&'static str>,
) -> io::Result<&'static str> {
    let path = repo_path.join(file);
    let kind = std::fs::read_to_string(&path)?;
    dir(&kind).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unknown store type `{kind}` in {}", path.display()),
        )
    })
}

/// jj's operation store rooted at `op_store/reef/`.
#[derive(Debug)]
pub(crate) struct ReefOpStore(SimpleOpStore);

impl ReefOpStore {
    /// The name in `.jj/repo/op_store/type`.
    pub(crate) const NAME: &'static str = "reef_op_store";

    /// The directory jj's store is rooted at, under `.jj/repo/op_store`.
    fn dir(op_store_path: &Path) -> PathBuf {
        op_store_path.join("reef")
    }

    pub(crate) fn init(
        op_store_path: &Path,
        root_data: RootOperationData,
    ) -> Result<Self, BackendInitError> {
        let dir = Self::dir(op_store_path);
        std::fs::create_dir(&dir).map_err(BackendInitError::new)?;
        Ok(Self(SimpleOpStore::init(&dir, root_data)?))
    }

    pub(crate) fn load(op_store_path: &Path, root_data: RootOperationData) -> Self {
        Self(SimpleOpStore::load(&Self::dir(op_store_path), root_data))
    }
}

#[async_trait]
impl OpStore for ReefOpStore {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn root_operation_id(&self) -> &OperationId {
        self.0.root_operation_id()
    }

    async fn read_view(&self, id: &ViewId) -> OpStoreResult<View> {
        self.0.read_view(id).await
    }

    async fn write_view(&self, contents: &View) -> OpStoreResult<ViewId> {
        self.0.write_view(contents).await
    }

    async fn read_operation(&self, id: &OperationId) -> OpStoreResult<Operation> {
        self.0.read_operation(id).await
    }

    async fn write_operation(&self, contents: &Operation) -> OpStoreResult<OperationId> {
        self.0.write_operation(contents).await
    }

    async fn resolve_operation_id_prefix(
        &self,
        prefix: &HexPrefix,
    ) -> OpStoreResult<PrefixResolution<OperationId>> {
        self.0.resolve_operation_id_prefix(prefix).await
    }

    async fn gc(&self, head_ids: &[OperationId], keep_newer: SystemTime) -> OpStoreResult<()> {
        self.0.gc(head_ids, keep_newer).await
    }
}

/// jj's op heads store rooted at `op_heads/reef/`.
#[derive(Debug)]
pub(crate) struct ReefOpHeadsStore(SimpleOpHeadsStore);

impl ReefOpHeadsStore {
    /// The name in `.jj/repo/op_heads/type`.
    pub(crate) const NAME: &'static str = "reef_op_heads_store";

    /// The directory jj's store is rooted at, under `.jj/repo/op_heads`.
    fn dir(op_heads_path: &Path) -> PathBuf {
        op_heads_path.join("reef")
    }

    pub(crate) fn init(
        op_heads_path: &Path,
        root_op_id: &OperationId,
    ) -> Result<Self, BackendInitError> {
        let dir = Self::dir(op_heads_path);
        std::fs::create_dir(&dir).map_err(BackendInitError::new)?;
        Ok(Self(SimpleOpHeadsStore::init(&dir, root_op_id)?))
    }

    pub(crate) fn load(op_heads_path: &Path) -> Self {
        Self(SimpleOpHeadsStore::load(&Self::dir(op_heads_path)))
    }
}

#[async_trait]
impl OpHeadsStore for ReefOpHeadsStore {
    fn name(&self) -> &str {
        Self::NAME
    }

    async fn update_op_heads(
        &self,
        old_ids: &[OperationId],
        new_id: &OperationId,
    ) -> Result<(), OpHeadsStoreError> {
        self.0.update_op_heads(old_ids, new_id).await
    }

    async fn get_op_heads(&self) -> Result<Vec<OperationId>, OpHeadsStoreError> {
        self.0.get_op_heads().await
    }

    async fn lock(&self) -> Result<Box<dyn OpHeadsStoreLock + '_>, OpHeadsStoreError> {
        self.0.lock().await
    }
}

/// jj's index store rooted at `index/reef/`.
#[derive(Debug)]
pub(crate) struct ReefIndexStore(DefaultIndexStore);

impl ReefIndexStore {
    /// The name in `.jj/repo/index/type`.
    pub(crate) const NAME: &'static str = "reef_index_store";

    /// The directory jj's store is rooted at, under `.jj/repo/index`.
    fn dir(index_path: &Path) -> PathBuf {
        index_path.join("reef")
    }

    pub(crate) fn init(index_path: &Path) -> Result<Self, BackendInitError> {
        let dir = Self::dir(index_path);
        std::fs::create_dir(&dir).map_err(BackendInitError::new)?;
        let store = DefaultIndexStore::init(&dir).map_err(BackendInitError::new)?;
        Ok(Self(store))
    }

    pub(crate) fn load(index_path: &Path) -> Result<Self, BackendLoadError> {
        let dir = Self::dir(index_path);
        // jj creates the directories inside this one, not this one, so an emptied index would
        // not open. No parent is created: between undo's renames there is no `.jj/repo`, and
        // making one would stop the second rename.
        match std::fs::create_dir(&dir) {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
                Err(error).context(&dir).map_err(BackendLoadError::new)
            }
            _ => Ok(Self(DefaultIndexStore::load(&dir))),
        }
    }
}

#[async_trait(?Send)]
impl IndexStore for ReefIndexStore {
    fn name(&self) -> &str {
        Self::NAME
    }

    async fn get_index_at_op(
        &self,
        op: &LoadedOperation,
        store: &Arc<Store>,
    ) -> IndexStoreResult<Box<dyn ReadonlyIndex>> {
        self.0.get_index_at_op(op, store).await
    }

    fn write_index(
        &self,
        index: Box<dyn MutableIndex>,
        op: &LoadedOperation,
    ) -> IndexStoreResult<Box<dyn ReadonlyIndex>> {
        self.0.write_index(index, op)
    }
}

/// jj's workspace store rooted at `workspace_store/reef/`. It resolves a relative path
/// against its directory's parent, so a path here is relative to
/// `.jj/repo/workspace_store`, not to `.jj/repo`.
#[derive(Debug)]
pub(crate) struct ReefWorkspaceStore(SimpleWorkspaceStore);

impl ReefWorkspaceStore {
    /// The name in `.jj/repo/workspace_store/type`.
    pub(crate) const NAME: &'static str = "reef_workspace_store";

    /// The directory jj's store is rooted at, under `.jj/repo/workspace_store`.
    fn dir(workspace_store_path: &Path) -> PathBuf {
        workspace_store_path.join("reef")
    }

    /// Whether the `workspace_store` at `workspace_store_path` holds a Reef map. Only "not
    /// found" says it does not: taking another failure for that would load an empty map.
    pub(crate) fn is_in(workspace_store_path: &Path) -> Result<bool, BackendLoadError> {
        let dir = Self::dir(workspace_store_path);
        // Not following a link, so one that leads nowhere fails to load.
        match std::fs::symlink_metadata(&dir) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error).context(&dir).map_err(BackendLoadError::new),
        }
    }

    pub(crate) fn init(workspace_store_path: &Path) -> Result<Self, BackendInitError> {
        let dir = Self::dir(workspace_store_path);
        std::fs::create_dir(&dir).map_err(BackendInitError::new)?;
        Ok(Self(SimpleWorkspaceStore::init(&dir)?))
    }

    pub(crate) fn load(workspace_store_path: &Path) -> Result<Self, BackendLoadError> {
        Ok(Self(SimpleWorkspaceStore::load(&Self::dir(
            workspace_store_path,
        ))?))
    }
}

impl WorkspaceStore for ReefWorkspaceStore {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn add(&self, workspace_name: &WorkspaceName, path: &Path) -> Result<(), WorkspaceStoreError> {
        self.0.add(workspace_name, path)
    }

    fn forget(&self, workspace_names: &[&WorkspaceName]) -> Result<(), WorkspaceStoreError> {
        self.0.forget(workspace_names)
    }

    fn rename(
        &self,
        old_name: &WorkspaceName,
        new_name: &WorkspaceName,
    ) -> Result<(), WorkspaceStoreError> {
        self.0.rename(old_name, new_name)
    }

    fn get_workspace_path(
        &self,
        workspace_name: &WorkspaceName,
    ) -> Result<Option<PathBuf>, WorkspaceStoreError> {
        self.0.get_workspace_path(workspace_name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loading_the_index_store_creates_no_parent_directory() {
        let dir = tempfile::tempdir().unwrap();
        let index = dir.path().join("repo/index");
        let error = ReefIndexStore::load(&index).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("Cannot access {}", index.join("reef").display())
        );
        assert!(!dir.path().join("repo").exists());
    }
}
