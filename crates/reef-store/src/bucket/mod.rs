//! The store's bucket: five S3 operations behind one trait (ADR 0129
//! decision 5).
//!
//! A [`Bucket`] makes one attempt. A [`Client`] wraps it with the timeout,
//! the retries, the bound on requests in flight and the metrics, so a fault
//! injected into the bucket underneath meets the same handling a real one
//! would.

mod client;
#[cfg(feature = "testing")]
pub mod fault;
#[cfg(feature = "testing")]
pub mod fs;
mod s3;
mod sigv4;

use std::ops::Range;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use hyper::body::Bytes;
use reef_error::{Classify, ErrorKind};

pub use client::{Attempts, BucketMetrics, Client, Owned, ProbeError, Slot};
pub use s3::S3Bucket;

/// An object's whole name in the bucket, its configured prefix included.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Key(String);

impl Key {
    /// The key `key`; `None` for one that could name the bucket itself rather
    /// than an object in it: the empty key does, and a server or proxy may
    /// rewrite a leading `/` or a `.` or `..` segment into it.
    pub fn new(key: impl Into<String>) -> Option<Self> {
        let key = key.into();
        (!key.is_empty() && !is_rewritable(&key)).then_some(Self(key))
    }

    /// The name, as the bucket lists it.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Whether a server or proxy may rewrite `path` in a request, which would
/// change what it names and break the signature.
pub(crate) fn is_rewritable(path: &str) -> bool {
    path.starts_with('/') || path.split('/').any(|part| part == "." || part == "..")
}

/// What must hold of the key for a PUT to take effect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Condition {
    /// Nothing: the object is written or overwritten.
    None,
    /// The key holds no object (`If-None-Match: *`).
    IfNoneMatch,
    /// The key holds the object with this `ETag` (`If-Match`).
    IfMatch(String),
}

impl Condition {
    /// Whether an object with `etag` at the key keeps a write under this
    /// condition from being applied. It does so only while it stays: once it
    /// is deleted, an `IfNoneMatch` write still on its way can land.
    fn rules_out(&self, etag: &str) -> bool {
        match self {
            Self::None => false,
            Self::IfNoneMatch => true,
            Self::IfMatch(replaced) => opaque(replaced) != opaque(etag),
        }
    }
}

/// An `ETag` without its weak mark and quotes, which a server or a proxy may
/// write on one answer and not on another.
fn opaque(etag: &str) -> &str {
    etag.strip_prefix("W/").unwrap_or(etag).trim_matches('"')
}

/// What a PUT did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Put {
    /// The object was written.
    Created {
        /// Its `ETag`, for a later [`Condition::IfMatch`].
        etag: String,
    },
    /// The condition did not hold, and nothing was written.
    PreconditionFailed,
}

/// One page of a listing.
#[derive(Clone, Copy, Debug)]
pub struct List<'a> {
    /// Keys start with this.
    pub prefix: &'a str,
    /// Keys that share a part up to this, after the prefix, are answered once
    /// as a common prefix.
    pub delimiter: Option<char>,
    /// Keys sort after this.
    pub start_after: Option<&'a str>,
    /// At most this many keys and common prefixes together.
    pub max_keys: u16,
    /// [`ListPage::next`] of the page before.
    pub continuation: Option<&'a str>,
}

/// The answer to a [`List`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ListPage {
    /// Each key, with when it was last written, in byte order.
    pub keys: Vec<(String, SystemTime)>,
    /// The common prefixes, in byte order.
    pub prefixes: Vec<String>,
    /// Where the next page starts; `None` on the last.
    pub next: Option<String>,
}

/// Why a bucket request failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum BucketError {
    /// No answer: the connection failed or broke.
    #[error("the bucket could not be reached: {0}")]
    Transport(String),
    /// No answer in time.
    #[error("the bucket did not answer within {} s", .0.as_secs())]
    Timeout(Duration),
    /// Another write of the key was in progress, so this conditional write
    /// was neither applied nor judged.
    #[error("the bucket answered 409 to a conditional write")]
    Conflict,
    /// A conditional write is refused again and again, yet the key it names
    /// holds nothing.
    #[error("the bucket refuses a conditional write of a key that holds nothing")]
    Vanished,
    /// The request was not sent: the caller may no longer write.
    #[error("the write was not sent: this replica is not the bucket's owner")]
    Withheld,
    /// The bucket refused the request.
    #[error("the bucket answered {status} {code}: {message}")]
    Status {
        /// The HTTP status.
        status: u16,
        /// S3's error code, such as `AccessDenied`; empty without a body.
        code: String,
        /// S3's message.
        message: String,
    },
    /// An answer that may not be what was asked for: a body whose end cannot
    /// be known, or other bytes than the range requested.
    #[error("the bucket's answer cannot be trusted: {0}")]
    Untrusted(String),
    /// The answer is not one S3 gives.
    #[error("the bucket's answer could not be read: {0}")]
    Malformed(String),
    /// The client cannot be built from its configuration.
    #[error("bucket setup: {0}")]
    Setup(String),
}

impl BucketError {
    /// Whether the same request may succeed if sent again.
    fn is_transient(&self) -> bool {
        matches!(
            self,
            Self::Transport(_)
                | Self::Timeout(_)
                | Self::Untrusted(_)
                | Self::Status {
                    status: 500 | 503,
                    ..
                }
        )
    }
}

impl Classify for BucketError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::Transport(_)
            | Self::Timeout(_)
            | Self::Conflict
            | Self::Vanished
            | Self::Withheld
            | Self::Untrusted(_) => ErrorKind::Unavailable,
            Self::Status { status: 403, .. } => ErrorKind::PermissionDenied,
            Self::Status { status, .. } if *status >= 500 => ErrorKind::Unavailable,
            Self::Status { .. } | Self::Malformed(_) => ErrorKind::Internal,
            Self::Setup(_) => ErrorKind::InvalidArgument,
        }
    }
}

/// The five operations the store asks of a bucket, one attempt each.
#[async_trait]
pub trait Bucket: Send + Sync + 'static {
    /// Writes `bytes` at `key` if `condition` holds.
    async fn put(&self, key: &Key, bytes: Bytes, condition: Condition) -> Result<Put, BucketError>;

    /// The object at `key`, or the bytes of `range` in it, with its `ETag`;
    /// `None` when there is no object.
    async fn get(
        &self,
        key: &Key,
        range: Option<Range<u64>>,
    ) -> Result<Option<(Bytes, String)>, BucketError>;

    /// The size of the object at `key`; `None` when there is none.
    async fn head(&self, key: &Key) -> Result<Option<u64>, BucketError>;

    /// Removes the object at `key`; a key with none is success.
    async fn delete(&self, key: &Key) -> Result<(), BucketError>;

    /// One page of keys (`ListObjectsV2`).
    async fn list(&self, request: &List<'_>) -> Result<ListPage, BucketError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_that_could_name_the_bucket_cannot_be_built() {
        for key in ["", "/", "//", "/a", ".", "..", "a/./b", "a/../..", "a/.."] {
            assert_eq!(Key::new(key), None, "{key:?}");
        }
        for key in ["a", "a/b", "a//b", ".a", "a..b", "p/", "..."] {
            assert!(Key::new(key).is_some(), "{key:?}");
        }
    }
}
