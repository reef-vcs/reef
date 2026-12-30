//! What a `.jj/repo` on disk holds, read without loading the repository, which would write an
//! index into it. For checking a copy of one.

use std::fs;
use std::io;
use std::path::Path;

use jj_lib::backend::CommitId;
use jj_lib::default_submodule_store::DefaultSubmoduleStore;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::{OpStore as _, OpStoreError, OperationId, RootOperationData};
use jj_lib::simple_op_store::SimpleOpStore;

use crate::jj::reef_backend::ReefBackend;
use crate::jj::{BackendKind, OperationIdHex, index_dir, op_heads_dir, op_store_dir};

/// Checks that each `type` file jj reads to open the `.jj/repo` at `repo` names a store Reef
/// loads.
///
/// # Errors
///
/// The first file, relative to `repo`, that cannot be read or names none, and why.
pub fn check_store_types(repo: &Path) -> Result<(), (&'static str, io::Error)> {
    let named = |file: &'static str, names: &[&str]| {
        // Read as jj's loader reads it: a trailing newline names no store.
        let kind = fs::read_to_string(repo.join(file)).map_err(|error| (file, error))?;
        if names.contains(&kind.as_str()) {
            return Ok(());
        }
        let error = format!("unknown store type `{kind}`");
        Err((file, io::Error::new(io::ErrorKind::InvalidData, error)))
    };
    named(
        "store/type",
        &[BackendKind::Git.as_str(), ReefBackend::NAME],
    )?;
    op_store_dir(repo).map_err(|error| ("op_store/type", error))?;
    op_heads_dir(repo).map_err(|error| ("op_heads/type", error))?;
    index_dir(repo).map_err(|error| ("index/type", error))?;
    named("submodule_store/type", &[DefaultSubmoduleStore::NAME])
}

/// Whether `op` is the root operation, which no operation store holds a file for.
#[must_use]
pub fn is_root_operation(op: &OperationIdHex) -> bool {
    op.as_str().bytes().all(|byte| byte == b'0')
}

/// The id, in hex, of the view that operation `op` names, read from the operation store in
/// `dir` (the directory [`op_store_dir`] names).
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
