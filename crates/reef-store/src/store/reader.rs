//! [`ObjectReader`]: verified reads of objects by id. It needs a database and
//! a bucket only: no lease and no running server.

use std::collections::HashMap;
use std::sync::Arc;

use futures::{StreamExt as _, TryStreamExt as _, stream};
use hyper::body::Bytes;
use prometheus_client::metrics::counter::Counter;
use reef_objects::ObjectId;
use reef_store_core::names::RepoId;

use crate::bucket::{BucketError, Client};
use crate::db::objects::{self, Stored};
use crate::db::{DbError, Pool};
use crate::segment::{SegmentId, segment_key};

/// Objects of one segment closer than this are read by one ranged GET.
const MERGE_GAP: u64 = 64 << 10;
/// Ranged GETs of one read in flight; the client bounds the replica's.
const IN_FLIGHT: usize = 16;

/// Why objects could not be read.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ReadError {
    #[error(transparent)]
    Db(#[from] DbError),
    #[error(transparent)]
    Bucket(#[from] BucketError),
    /// The thread that hashed did not finish.
    #[error(transparent)]
    Task(#[from] tokio::task::JoinError),
}

/// Reads a repository's objects from its rows and segments.
#[derive(Clone)]
pub(crate) struct ObjectReader {
    pool: Pool,
    bucket: Arc<Client>,
    prefix: String,
    corrupt: Counter,
}

/// One ranged GET and the objects it answers.
struct Range {
    segment: SegmentId,
    start: u64,
    end: u64,
    objects: Vec<(ObjectId, Stored)>,
}

/// The GETs that cover `rows`.
fn ranges(rows: &HashMap<ObjectId, Stored>) -> Vec<Range> {
    let mut wanted: Vec<(ObjectId, Stored)> = rows.iter().map(|(id, row)| (*id, *row)).collect();
    wanted.sort_unstable_by_key(|(_, row)| (row.segment, row.offset));
    let mut ranges: Vec<Range> = Vec::new();
    for (id, row) in wanted {
        let start = u64::from(row.offset);
        let end = start + u64::from(row.size);
        match ranges.last_mut() {
            Some(range) if range.segment == row.segment && start < range.end + MERGE_GAP => {
                range.end = range.end.max(end);
                range.objects.push((id, row));
            }
            _ => ranges.push(Range {
                segment: row.segment,
                start,
                end,
                objects: vec![(id, row)],
            }),
        }
    }
    ranges
}

/// The objects of `read` whose bytes are their own, and those whose are not.
fn verified(read: Vec<(Range, Bytes)>) -> (HashMap<ObjectId, Arc<[u8]>>, Vec<ObjectId>) {
    let mut found = HashMap::new();
    let mut wrong = Vec::new();
    for (range, body) in read {
        for (id, row) in range.objects {
            let at = usize::try_from(u64::from(row.offset) - range.start).unwrap_or(usize::MAX);
            let bytes = at
                .checked_add(row.size as usize)
                .and_then(|end| body.get(at..end))
                .filter(|bytes| ObjectId::of(bytes) == id);
            match bytes {
                Some(bytes) => {
                    found.insert(id, Arc::from(bytes));
                }
                None => wrong.push(id),
            }
        }
    }
    (found, wrong)
}

impl ObjectReader {
    pub(crate) fn new(pool: Pool, bucket: Arc<Client>, prefix: String, corrupt: Counter) -> Self {
        Self {
            pool,
            bucket,
            prefix,
            corrupt,
        }
    }

    /// The rows of those of `ids` the repository holds.
    pub(crate) async fn rows(
        &self,
        repo: RepoId,
        ids: &[ObjectId],
    ) -> Result<HashMap<ObjectId, Stored>, ReadError> {
        Ok(self
            .pool
            .read(async |client| objects::stored(client, repo, ids).await)
            .await?)
    }

    /// The encodings of `rows`, each hashed again. One whose bytes are gone
    /// from the bucket, or are not its own, is left out, logged and counted:
    /// it is an object the store lacks, and is never sent.
    pub(crate) async fn bytes(
        &self,
        repo: RepoId,
        rows: &HashMap<ObjectId, Stored>,
    ) -> Result<HashMap<ObjectId, Arc<[u8]>>, ReadError> {
        // Made before the stream: the compiler cannot follow a closure that
        // borrows through a call that is `Send`.
        let reads: Vec<_> = ranges(rows)
            .into_iter()
            .map(|range| self.range(repo, range))
            .collect();
        let read: Vec<(Range, Bytes)> = stream::iter(reads)
            .buffer_unordered(IN_FLIGHT)
            .try_collect()
            .await?;
        // Hashing takes as long as the bytes are, so it is not done here.
        let (found, wrong) = tokio::task::spawn_blocking(move || verified(read)).await?;
        for id in wrong {
            self.corrupt.inc();
            tracing::error!(
                repository_id = %repo,
                object_id = %id.hex(),
                "the bucket holds no bytes of this object, or other bytes"
            );
        }
        Ok(found)
    }

    /// The encodings of those of `ids` the repository holds.
    #[cfg_attr(
        not(feature = "testing"),
        expect(dead_code, reason = "R4.11's object source is its first caller")
    )]
    pub(crate) async fn read(
        &self,
        repo: RepoId,
        ids: &[ObjectId],
    ) -> Result<Vec<(ObjectId, Option<Arc<[u8]>>)>, ReadError> {
        let rows = self.rows(repo, ids).await?;
        let bytes = self.bytes(repo, &rows).await?;
        Ok(ids.iter().map(|id| (*id, bytes.get(id).cloned())).collect())
    }

    /// What the bucket holds of `range`; nothing where the segment is gone or
    /// cut short of it.
    async fn range(&self, repo: RepoId, range: Range) -> Result<(Range, Bytes), ReadError> {
        let key = segment_key(&self.prefix, repo, range.segment)?;
        let found = match self.bucket.get(&key, Some(range.start..range.end)).await {
            Ok(found) => found,
            Err(BucketError::Status { status: 416, .. }) => None,
            Err(error) => return Err(error.into()),
        };
        let body = found.map(|(body, _)| body).unwrap_or_default();
        Ok((range, body))
    }
}
