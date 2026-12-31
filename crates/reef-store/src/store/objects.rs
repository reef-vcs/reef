//! `CheckObjects` and `PutObjects` (ADR 0129 decisions 5 to 7 and 10).
//!
//! A segment's row is committed, pending, before its PUT, and no transaction
//! is open across it. The object rows and the live segment row are committed
//! together after it, so an object is missing until its verified bytes are in
//! the bucket and its row says where.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use hyper::body::Bytes;
use reef_api::store::auth::Caller;
use reef_api::store::v1;
use reef_objects::ObjectId;
use reef_store_core::closure::{ClosureWalk, Node};
use reef_store_core::errors::{exhausted, unavailable, unavailable_cause};
use reef_store_core::limits::RETAIN_FLOOR_MS;
use reef_store_core::names::RepoId;
use reef_store_core::objects::{
    Edge, Verified, batch_complete, inspect, ts, validate_check, validate_put,
};
use tonic::Status;

use super::access::Granted;
use super::reader::ReadError;
use super::write::Fault;
use super::{RETRY_AFTER_MS, Replica, not_owner, system_time};
use crate::bucket::{Attempts, BucketError, Condition};
use crate::db::{objects, usage};
use crate::segment::{SegmentId, segment_key};

/// The most objects one call's completeness walk reads; what it has not
/// reached by then answers `PRESENT`, which is true of any stored object.
const WALK_BUDGET: usize = 10_000;
/// The most bytes of encodings one walk reads, at least one object's. It holds
/// their decoded edges while it walks, so the object budget alone would let one
/// call hold 10,000 objects of 16 MiB. What is past it answers `PRESENT` too.
const WALK_BYTES: u32 = 32 << 20;
/// How far replicas' clocks may be apart. A writer records what it revives
/// when it had expired by this much after now (ADR 0129 decision 10).
const SKEW_MARGIN: Duration = Duration::from_mins(5);
/// What a call that lost to another writer waits.
pub(super) const CONTENDED_AFTER_MS: u64 = 100;

/// The times one call writes with.
#[derive(Clone, Copy)]
pub(super) struct Times {
    pub(super) now: SystemTime,
    /// What the call keeps is kept until then, and it says so.
    pub(super) until: SystemTime,
    until_ms: i64,
    /// A row that had expired by then may be in a collection under way.
    pub(super) expired: SystemTime,
}

impl Times {
    fn new(now_ms: i64, window: Duration) -> Self {
        let window = i64::try_from(window.as_millis()).unwrap_or(i64::MAX);
        let now = system_time(now_ms);
        let until_ms = now_ms.saturating_add(window.max(RETAIN_FLOOR_MS));
        Self {
            now,
            until: system_time(until_ms),
            until_ms,
            expired: now + SKEW_MARGIN,
        }
    }
}

/// Sorted, each id once: the order rows are locked in.
fn sorted(ids: &[ObjectId]) -> Vec<ObjectId> {
    let mut ids = ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    ids
}

pub(super) fn state_of(complete: bool) -> v1::ObjectState {
    if complete {
        v1::ObjectState::Complete
    } else {
        v1::ObjectState::Present
    }
}

impl Replica {
    /// The repository a call writes, which a blocked one and a replica that
    /// does not own the bucket refuse.
    fn writable(&self, granted: &Granted) -> Result<RepoId, Status> {
        let repository = granted.repository();
        if repository.blocked {
            return Err(unavailable_cause("repository_blocked", RETRY_AFTER_MS));
        }
        if self.owner.held().is_none() {
            return Err(not_owner());
        }
        Ok(repository.id)
    }

    /// `CheckObjects`, for a repository the caller may write.
    pub(crate) async fn check_objects(
        &self,
        granted: &Granted,
        request: v1::CheckObjectsRequest,
    ) -> Result<v1::CheckObjectsResponse, Status> {
        let repo = self.writable(granted)?;
        let asked = validate_check(&request)?;
        let ids: Arc<[ObjectId]> = sorted(&asked).into();
        let now_ms = self.clock.now_ms();
        // Extending is the read: what is answered present was there to be kept.
        let (times, held) = self
            .write_once(repo, move |tx| {
                let ids = ids.clone();
                Box::pin(async move {
                    let times = Times::new(now_ms, objects::retention(tx).await?);
                    let held = objects::extend(tx, repo, &ids, times.until, times.expired).await?;
                    Ok((times, held))
                })
            })
            .await?;
        let incomplete: Vec<ObjectId> = held
            .iter()
            .filter(|(_, complete)| !**complete)
            .map(|(id, _)| *id)
            .collect();
        let whole = self
            .complete_closures(repo, &incomplete, HashMap::new())
            .await?;
        let states = asked
            .iter()
            .map(|id| {
                i32::from(match held.get(id) {
                    None => v1::ObjectState::Missing,
                    Some(complete) => state_of(*complete || whole.contains(id)),
                })
            })
            .collect();
        Ok(v1::CheckObjectsResponse {
            states,
            retained_until: Some(ts(times.until_ms)),
        })
    }

    /// `PutObjects`, for a repository the caller may write. Whole objects are
    /// stored first, then each part in the request's order, each step
    /// committed on its own, so a call that fails keeps what it stored.
    pub(crate) async fn put_objects(
        &self,
        caller: &Caller,
        granted: &Granted,
        request: v1::PutObjectsRequest,
    ) -> Result<v1::PutObjectsResponse, Status> {
        let repo = self.writable(granted)?;
        let valid = blocking(move || validate_put(request)).await??;
        let quota = self.quota;
        let read = self.pool.read(async |client| {
            let over = usage::over_quota(client, repo, &quota).await;
            let window = objects::retention(client).await;
            Ok((over?, window?))
        });
        let (over, window) = read.await.map_err(|error| self.failed(error))?;
        if let Some(limit) = over {
            self.metrics.refused(limit);
            return Err(exhausted(limit, RETRY_AFTER_MS));
        }
        let times = Times::new(self.clock.now_ms(), window);
        let stripe = usage::stripe_of(&caller.token_id);
        let ids: Vec<Vec<u8>> = valid
            .wholes
            .iter()
            .map(|object| object.id.as_bytes().to_vec())
            .collect();
        let asked: Vec<ObjectId> = valid.wholes.iter().map(|object| object.id).collect();
        let edges: HashMap<ObjectId, Vec<Edge>> = valid
            .wholes
            .iter()
            .map(|object| (object.id, object.edges.clone()))
            .collect();
        let mut complete = self.put_wholes(repo, stripe, times, valid.wholes).await?;
        let mut parts = Vec::with_capacity(valid.parts.len());
        for part in valid.parts {
            let id = part.id;
            let put = self
                .put_part(repo, &caller.token_id, times, Arc::new(part))
                .await?;
            if let Some(found) = put.complete {
                complete.insert(id, found);
            }
            parts.push((id, put));
        }
        // After the parts, which may be what a whole object lacked.
        let incomplete: Vec<ObjectId> = complete
            .iter()
            .filter(|(_, complete)| !**complete)
            .map(|(id, _)| *id)
            .collect();
        let whole = self.complete_closures(repo, &incomplete, edges).await?;
        let state = |id: &ObjectId| {
            complete
                .get(id)
                .map(|complete| i32::from(state_of(*complete || whole.contains(id))))
        };
        let states = asked
            .iter()
            .map(|id| state(id).unwrap_or(i32::from(v1::ObjectState::Unspecified)))
            .collect();
        let parts = parts
            .into_iter()
            .map(|(id, put)| v1::PartResult {
                id: id.as_bytes().to_vec(),
                received: put.received,
                state: put
                    .complete
                    .and_then(|_| state(&id))
                    .unwrap_or(i32::from(v1::ObjectState::Unspecified)),
            })
            .collect();
        Ok(v1::PutObjectsResponse {
            ids,
            states,
            parts,
            retained_until: Some(ts(times.until_ms)),
        })
    }

    /// Stores a call's whole objects in one segment of those the repository
    /// lacks, and answers each one's `complete` flag.
    async fn put_wholes(
        &self,
        repo: RepoId,
        stripe: i16,
        times: Times,
        mut wholes: Vec<Verified>,
    ) -> Result<HashMap<ObjectId, bool>, Status> {
        wholes.sort_unstable_by_key(|object| object.id);
        wholes.dedup_by_key(|object| object.id);
        if wholes.is_empty() {
            return Ok(HashMap::new());
        }
        let ids: Arc<[ObjectId]> = wholes.iter().map(|object| object.id).collect();
        // Again when a row this call built on was collected meanwhile.
        for _ in 0..2 {
            let held = self
                .pool
                .read(async |client| objects::held(client, repo, &ids).await)
                .await
                .map_err(|error| self.failed(error))?;
            let absent: Arc<[Verified]> = wholes
                .iter()
                .filter(|object| !held.contains(&object.id))
                .cloned()
                .collect();
            let segment = if absent.is_empty() {
                None
            } else {
                let bytes: Vec<u8> = absent
                    .iter()
                    .flat_map(|object| object.encoding.iter().copied())
                    .collect();
                Some(self.write_segment(repo, Bytes::from(bytes)).await?)
            };
            let settled = self
                .settle(repo, stripe, times, ids.clone(), absent, segment)
                .await?;
            if let Some(complete) = settled {
                return Ok(complete);
            }
        }
        Err(unavailable(CONTENDED_AFTER_MS))
    }

    /// Commits the rows of `absent`, whose bytes are in `segment`, and keeps
    /// the call's other ids. `None` when one of those is no longer there.
    async fn settle(
        &self,
        repo: RepoId,
        stripe: i16,
        times: Times,
        ids: Arc<[ObjectId]>,
        absent: Arc<[Verified]>,
        segment: Option<SegmentId>,
    ) -> Result<Option<HashMap<ObjectId, bool>>, Status> {
        let stored = self
            .write(repo, move |tx| {
                let (ids, absent) = (ids.clone(), absent.clone());
                Box::pin(async move {
                    let new: HashSet<ObjectId> = absent.iter().map(|object| object.id).collect();
                    let below: Vec<ObjectId> = absent
                        .iter()
                        .flat_map(|object| &object.edges)
                        .map(|edge| edge.id)
                        .filter(|id| !new.contains(id))
                        .collect();
                    let known = objects::children(tx, repo, &sorted(&below), times.expired).await?;
                    let flags = batch_complete(&absent, &known);
                    let mut offset = 0_u32;
                    let rows: Vec<objects::New<'_>> = absent
                        .iter()
                        .zip(flags)
                        .map(|(object, complete)| {
                            let row = objects::New {
                                object,
                                offset,
                                complete,
                            };
                            // A segment is at most 3 MiB.
                            offset += u32::try_from(object.encoding.len()).unwrap_or(u32::MAX);
                            row
                        })
                        .collect();
                    let inserted = match segment {
                        Some(segment) => {
                            objects::insert(tx, repo, segment, &rows, times.until, times.now)
                                .await?
                        }
                        None => HashSet::new(),
                    };
                    let others: Vec<ObjectId> = ids
                        .iter()
                        .filter(|id| !inserted.contains(id))
                        .copied()
                        .collect();
                    let mut complete =
                        objects::extend(tx, repo, &others, times.until, times.expired).await?;
                    if complete.len() != others.len() {
                        return Err(Fault::Again);
                    }
                    let mut added = usage::Usage::default();
                    for row in rows.iter().filter(|row| inserted.contains(&row.object.id)) {
                        complete.insert(row.object.id, row.complete);
                        added.objects += 1;
                        added.bytes += i64::try_from(row.object.encoding.len()).unwrap_or(i64::MAX);
                        added.edge_bytes +=
                            i64::try_from(row.object.edges.len() * reef_objects::ID_LEN)
                                .unwrap_or(i64::MAX);
                    }
                    if let Some(segment) = segment {
                        objects::settle_segment(
                            tx,
                            repo,
                            segment,
                            inserted.len(),
                            added.bytes,
                            times.now,
                        )
                        .await?;
                    }
                    usage::add(tx, repo, stripe, added).await?;
                    Ok((complete, added))
                })
            })
            .await?;
        Ok(stored.map(|(complete, added)| {
            self.counted(added);
            complete
        }))
    }

    /// Counts what a committed transaction stored.
    pub(super) fn counted(&self, added: usage::Usage) {
        let count = |value: i64| u64::try_from(value).unwrap_or(0);
        self.metrics.objects_stored.inc_by(count(added.objects));
        self.metrics.object_bytes_stored.inc_by(count(added.bytes));
    }

    /// Writes `bytes` as a new segment of `repo`, which no object row names
    /// yet: its pending row first, committed as any write is, then the object,
    /// with no transaction open.
    pub(super) async fn write_segment(
        &self,
        repo: RepoId,
        bytes: Bytes,
    ) -> Result<SegmentId, Status> {
        let segment = SegmentId::random().ok_or_else(|| unavailable(RETRY_AFTER_MS))?;
        let held = self.owner.held().ok_or_else(not_owner)?;
        let (length, now) = (bytes.len(), system_time(self.clock.now_ms()));
        self.write_once(repo, move |tx| {
            Box::pin(
                async move { Ok(objects::pending_segment(tx, repo, segment, length, now).await?) },
            )
        })
        .await?;
        let key =
            segment_key(&self.prefix, repo, segment).map_err(|error| bucket_failed(&error))?;
        let may_write = || self.owner.still(&held);
        let attempts = Attempts {
            may_write: &may_write,
            ..Attempts::default()
        };
        match self
            .bucket
            .put_under(&key, bytes, Condition::None, attempts)
            .await
        {
            Ok(_) => Ok(segment),
            Err(BucketError::Withheld) => Err(not_owner()),
            Err(error) => Err(bucket_failed(&error)),
        }
    }

    /// Marks and answers every incomplete object under `roots` whose closure
    /// is whole (ADR 0129 decision 6). The call has just extended the roots,
    /// so nothing under them can be collected while this reads, and it reads
    /// with no transaction open. `edges` are those the call has decoded.
    pub(super) async fn complete_closures(
        &self,
        repo: RepoId,
        roots: &[ObjectId],
        mut edges: HashMap<ObjectId, Vec<Edge>>,
    ) -> Result<HashSet<ObjectId>, Status> {
        if roots.is_empty() {
            return Ok(HashSet::new());
        }
        // Never closed. Waited for within the call's deadline.
        let _walking = self
            .walks
            .acquire()
            .await
            .map_err(|_| unavailable(RETRY_AFTER_MS))?;
        let mut bytes_left = WALK_BYTES;
        let mut walk = ClosureWalk::new(roots, Some(WALK_BUDGET));
        while let Some(ids) = walk.wants() {
            let rows = self
                .reader
                .rows(repo, &ids)
                .await
                .map_err(|error| self.unread(error))?;
            let mut unread = HashMap::new();
            for (id, row) in &rows {
                if !row.complete
                    && !edges.contains_key(id)
                    && let Some(left) = bytes_left.checked_sub(row.size)
                {
                    bytes_left = left;
                    unread.insert(*id, *row);
                }
            }
            let read = self
                .reader
                .bytes(repo, &unread)
                .await
                .map_err(|error| self.unread(error))?;
            for (id, bytes) in read {
                if let Ok((_, found)) = inspect(&bytes) {
                    edges.insert(id, found);
                }
            }
            for id in ids {
                // One that was not read completes nothing above it, as one
                // the store lacks does.
                let node = rows.get(&id).and_then(|row| {
                    let edges = if row.complete {
                        None
                    } else {
                        Some(edges.remove(&id)?)
                    };
                    Some(Node {
                        facts: row.facts,
                        complete: row.complete,
                        edges,
                    })
                });
                walk.feed(id, node);
            }
        }
        let whole: Arc<[ObjectId]> = sorted(&walk.whole()).into();
        if !whole.is_empty() {
            let flagged = whole.clone();
            self.write_once(repo, move |tx| {
                let flagged = flagged.clone();
                Box::pin(async move { Ok(objects::set_complete(tx, repo, &flagged).await?) })
            })
            .await?;
        }
        Ok(whole.iter().copied().collect())
    }

    fn unread(&self, error: ReadError) -> Status {
        match error {
            ReadError::Db(error) => self.failed(error),
            ReadError::Bucket(error) => bucket_failed(&error),
        }
    }
}

fn bucket_failed(error: &BucketError) -> Status {
    tracing::warn!(error = %error, "a request failed on the bucket");
    unavailable(RETRY_AFTER_MS)
}

/// `work` on the blocking pool: hashing and decoding take as long as the bytes
/// are.
pub(super) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Status> {
    tokio::task::spawn_blocking(work).await.map_err(|error| {
        tracing::error!(error = %error, "verifying objects failed");
        unavailable(RETRY_AFTER_MS)
    })
}
