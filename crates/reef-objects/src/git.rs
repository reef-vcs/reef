//! Git object ids, computed by Reef itself (ADR 0128 decision 15): moved from
//! `reef-executor/src/githash.rs` and generalized over SHA-1 and SHA-256.

use reef_error::{Classify, ErrorKind};

use crate::object::FormatError;

/// A git hash kind: SHA-1 (20-byte ids, collision-detecting) or SHA-256 (32-byte ids).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GitHash {
    /// Git's original SHA-1, through `sha1dc`.
    Sha1,
    /// Git's SHA-256 object format.
    Sha256,
}

/// A git object id: 20 bytes for SHA-1, 32 for SHA-256.
pub type ObjectId = Vec<u8>;

/// Why entries do not form a tree.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum TreeError {
    /// A path with an empty, `.`, `..` or `.git` component, or a NUL.
    #[error("{0:?} is not a path a tree can hold")]
    BadPath(String),
    /// A path that is both a file and a directory, or listed twice.
    #[error("{0:?} is listed twice, or both as a file and as a directory")]
    Clash(String),
    /// A digest collision attack was detected.
    #[error("SHA-1 collision attack detected while hashing {0}")]
    Collision(String),
    /// An id that is not the right number of hex digits.
    #[error("{0:?} is not a git object id")]
    BadId(String),
}

impl Classify for TreeError {
    fn kind(&self) -> ErrorKind {
        match self {
            TreeError::Collision(_) => ErrorKind::Internal,
            TreeError::BadPath(_) | TreeError::Clash(_) | TreeError::BadId(_) => {
                ErrorKind::InvalidArgument
            }
        }
    }
}

/// A `hex` of a git object id.
pub fn hex(_id: &ObjectId) -> String {
    String::new()
}

/// A tree entry for [`tree_id`]: a name, an octal mode and the entry's git id.
#[derive(Clone, Copy, Debug)]
pub struct GitEntry<'a> {
    /// The entry's name in bytes.
    pub name: &'a [u8],
    /// The entry's git mode, the numeric value of git's octal mode (for example `0o100644`).
    pub mode: u32,
    /// The entry's git object id: 20 bytes for SHA-1, 32 for SHA-256.
    pub id: &'a [u8],
}

/// The id of a blob holding the bytes of `content`.
pub fn blob_id(_kind: GitHash, _content: impl std::io::Read) -> std::io::Result<ObjectId> {
    Ok(ObjectId::new())
}

/// The id of a tree with `entries`, in git's order and with git's mode spelling.
pub fn tree_id(_kind: GitHash, _entries: &[GitEntry<'_>]) -> Result<ObjectId, TreeError> {
    Ok(ObjectId::new())
}

/// The git commit id of a raw commit body, with git's `commit <len>\0` header.
pub fn commit_id(_kind: GitHash, _git_origin: &[u8]) -> Result<ObjectId, TreeError> {
    Ok(ObjectId::new())
}

/// The raw object id in a git commit body's `tree` header (20 or 32 bytes).
pub fn origin_tree(_git_origin: &[u8]) -> Result<ObjectId, FormatError> {
    Err(FormatError::MalformedOrigin("not implemented"))
}

/// A git commit body's `gpgsig` signature and the body without that header.
pub fn origin_signature(_git_origin: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    None
}
