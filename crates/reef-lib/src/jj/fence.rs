//! Where a Reef-backend repository keeps its operation store and operation heads (ADR 0128,
//! amendment of 2026-12-29): jj's own stores, in other directories and under other store
//! types.
//!
//! Migration renames a Reef repository over `.jj/repo`, and undo renames git's back. A
//! process that loaded the one that moved away still works by path. Its publish would add a
//! head whose parent is not in the op store, and its `gc` would delete the operations it did
//! not list as reachable. Neither finds its directory, so both fail instead.

use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use async_trait::async_trait;
use jj_lib::backend::BackendInitError;
use jj_lib::object_id::{HexPrefix, PrefixResolution};
use jj_lib::op_heads_store::{OpHeadsStore, OpHeadsStoreError, OpHeadsStoreLock};
use jj_lib::op_store::{
    OpStore, OpStoreResult, Operation, OperationId, RootOperationData, View, ViewId,
};
use jj_lib::simple_op_heads_store::SimpleOpHeadsStore;
use jj_lib::simple_op_store::SimpleOpStore;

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
