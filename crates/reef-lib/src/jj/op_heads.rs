//! Where a Reef-backend repository keeps its operation heads (ADR 0128, amendment of
//! 2026-12-29): jj's own store, in another directory and under another store type.
//!
//! Migration renames a Reef repository over `.jj/repo`. A process that loaded the git store
//! before that still writes by path, and its operation's parent is not in the new op store, so
//! publishing it would leave the repository unable to open. Its heads directory,
//! `op_heads/heads`, is not there, so it fails instead.

use std::path::Path;

use async_trait::async_trait;
use jj_lib::backend::BackendInitError;
use jj_lib::op_heads_store::{OpHeadsStore, OpHeadsStoreError, OpHeadsStoreLock};
use jj_lib::op_store::OperationId;
use jj_lib::simple_op_heads_store::SimpleOpHeadsStore;

/// The heads directory of a Reef-backend repository, relative to `.jj/repo`.
const REEF_HEADS: &str = "op_heads/reef/heads";

/// The directory holding the operation heads, and jj's lock on them, of the `.jj/repo` at
/// `repo_path`, relative to it.
pub fn op_heads_dir(repo_path: &Path) -> &'static str {
    // A git repository, and a Reef one made before the amendment, use jj's directory.
    if repo_path.join(REEF_HEADS).is_dir() {
        REEF_HEADS
    } else {
        "op_heads/heads"
    }
}

/// jj's op heads store rooted at `op_heads/reef/`.
#[derive(Debug)]
pub(crate) struct ReefOpHeadsStore(SimpleOpHeadsStore);

impl ReefOpHeadsStore {
    /// The name in `.jj/repo/op_heads/type`.
    pub(crate) const NAME: &'static str = "reef_op_heads_store";

    /// The directory jj's store is rooted at, under `.jj/repo/op_heads`.
    fn dir(op_heads_path: &Path) -> std::path::PathBuf {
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
