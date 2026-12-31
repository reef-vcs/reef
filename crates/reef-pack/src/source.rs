//! The lazy-fetch seam (ADR 0128 decision 13): `ObjectSource`, `ObjectSink`, `Want` and
//! `Closure`. R4.04 replaces the policy behind the same trait.

use std::future::Future;
use std::pin::Pin;

use reef_error::{Classify, ErrorKind};
use reef_objects::ObjectId;

use crate::cache::CacheError;

/// How much of a requested object's closure a fetch asks the source for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Closure {
    /// Only the named objects themselves.
    #[default]
    Exact,
    /// Each named object and the trees it reaches.
    Trees,
    /// Each named object and every file it reaches.
    Files,
}

/// One fetch request: the ids wanted, the closure to bring, path prefixes to narrow a tree or
/// file closure, and the ids the caller already holds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Want {
    /// The object ids wanted.
    pub ids: Vec<ObjectId>,
    /// How much of each id's closure to fetch.
    pub closure: Closure,
    /// Path prefixes that narrow a `Trees` or `Files` closure; empty means all paths.
    pub path_prefixes: Vec<String>,
    /// Root trees whose closure, as `closure` says and under `path_prefixes`, the caller still
    /// holds whole. A source skips what they hold, so a caller that holds less is not told about
    /// files it lacks.
    pub have: Vec<ObjectId>,
}

/// Why a source could not complete a fetch.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SourceError {
    /// The source could not be reached or did not answer.
    #[error("the source is unavailable: {0}")]
    Unavailable(String),
    /// The source refused the request.
    #[error("the source refused the request: {0}")]
    Refused(String),
    /// A delivery failed verification or could not be stored.
    #[error("the source's delivery could not be stored: {0}")]
    Sink(String),
    /// Any other source failure.
    #[error("{0}")]
    Other(String),
}

impl Classify for SourceError {
    fn kind(&self) -> ErrorKind {
        match self {
            SourceError::Unavailable(_) => ErrorKind::Unavailable,
            SourceError::Refused(_) => ErrorKind::Conflict,
            SourceError::Sink(_) | SourceError::Other(_) => ErrorKind::Internal,
        }
    }
}

impl From<CacheError> for SourceError {
    fn from(error: CacheError) -> SourceError {
        SourceError::Sink(error.to_string())
    }
}

/// Where an `ObjectSource` delivers raw encodings: the cache's verifying insert.
pub trait ObjectSink: Send + Sync {
    /// Inserts an encoding. `complete` becomes `on_store`, and lets a delivered tree record its
    /// files' sizes. A source does not pass a store's `COMPLETE` answer through: it carries no
    /// epoch and does not say that a ref holds the object.
    fn put(&self, encoding: &[u8], complete: bool) -> Result<ObjectId, CacheError>;
}

/// A source of objects for the local cache. Its future runs on any executor: no tokio handle
/// or task-local state is used.
pub trait ObjectSource: Send + Sync + std::fmt::Debug {
    /// Delivers objects to `sink` and returns the ids the remote does not have.
    fn fetch<'a>(
        &'a self,
        want: Want,
        sink: &'a dyn ObjectSink,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<ObjectId>, SourceError>> + Send + 'a>>;
}
