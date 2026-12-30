//! What a `.jj/repo` on disk holds, read without loading the repository, which would write an
//! index into it. For checking a copy of one.

use std::path::Path;

use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::{OpStore as _, OpStoreError, OperationId, RootOperationData};
use jj_lib::simple_op_store::SimpleOpStore;

use crate::jj::OperationIdHex;

/// The id, in hex, of the view that operation `op` names, read from the operation store in
/// `dir` (the directory [`op_store_dir`](crate::jj::op_store_dir) names).
///
/// # Errors
///
/// The operation cannot be read, or `op` is not an operation id.
pub async fn view_of(dir: &Path, op: &OperationIdHex) -> Result<String, OpStoreError> {
    // Only the root operation, which is not stored, uses the root commit.
    let store = SimpleOpStore::load(
        dir,
        RootOperationData {
            root_commit_id: CommitId::from_bytes(&[0; 20]),
        },
    );
    let id = OperationId::try_from_hex(op.as_str()).ok_or_else(|| {
        OpStoreError::Other(format!("`{}` is not an operation id", op.as_str()).into())
    })?;
    Ok(store.read_operation(&id).await?.view_id.hex())
}
