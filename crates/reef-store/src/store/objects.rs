//! `CheckObjects` and `PutObjects` (ADR 0129 decisions 5 to 7 and 10).
//!
//! A segment's row is committed, pending, before its PUT, and no transaction
//! is open across it. The object rows and the live segment row are committed
//! together after it, so an object is missing until its verified bytes are in
//! the bucket and its row says where.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use hyper::body::Bytes;
use reef_api::store::auth::Caller;
use reef_api::store::v1;
use reef_objects::ObjectId;
use reef_store_core::closure::{ClosureWalk, Node};
use reef_store_core::errors::{exhausted, unavailable, unavailable_cause};
use reef_store_core::names::RepoId;
use reef_store_core::objects::{
    Edge, ValidPart, ValidPut, Verified, batch_complete, check_part_sizes, inspect, ts,
    validate_check, validate_put,
};
use tokio::sync::OwnedSemaphorePermit;
use tokio::time::timeout;
use tonic::Status;

use super::access::Granted;
use super::reader::ReadError;
use super::write::{Fault, retained_until_ms};
use super::{RETRY_AFTER_MS, Replica, not_owner};
use crate::bucket::{Attempts, BucketError, Condition};
use crate::db::objects::Stored;
use crate::db::{objects, usage};
use crate::segment::{SegmentId, segment_key};

/// The most objects one call's completeness walk reads; what it has not
/// reached by then answers `PRESENT`, which is true of any stored object.
const WALK_BUDGET: usize = 10_000;
/// The most bytes of encodings one walk reads, at least one object's. It holds
/// their decoded edges while it walks, so the object budget alone would let one
/// call hold 10,000 objects of 16 MiB. What is past it answers `PRESENT` too.
const WALK_BYTES: u32 = 16 << 20;
/// How long a call waits for one of the replica's places for a walk.
const WALK_WAIT: Duration = Duration::from_secs(1);
/// What a call that lost to another writer waits.
pub(super) const CONTENDED_AFTER_MS: u64 = 100;

/// What a walk holds between two reads, moved to the blocking pool and back.
struct Walking {
    walk: ClosureWalk,
    /// The edges of objects the call put, which are decoded already.
    decoded: HashMap<ObjectId, Vec<Edge>>,
    bytes_left: u32,
    /// Held by whatever holds the walk, so that a call given up leaves no
    /// more walks at work than there are places.
    _place: OwnedSemaphorePermit,
}

impl Walking {
    /// Answers one round: what `ids` are, by their rows and the bytes `read`.
    fn feed(
        &mut self,
        ids: Vec<ObjectId>,
        rows: &HashMap<ObjectId, Stored>,
        read: &HashMap<ObjectId, Arc<[u8]>>,
    ) {
        for id in ids {
            // One that was not read completes nothing above it, as one the
            // store lacks does.
            let node = rows.get(&id).and_then(|row| {
                let edges = if row.complete {
                    None
                } else {
                    Some(match self.decoded.remove(&id) {
                        Some(edges) => edges,
                        None => inspect(read.get(&id)?).ok()?.1,
                    })
                };
                Some(Node {
                    facts: row.facts,
                    complete: row.complete,
                    edges,
                })
            });
            self.walk.feed(id, node);
        }
    }
}

/// Whether `part` can add nothing to a partial upload: it only asks what is
/// held (an empty part at offset 0, as a client begins and resumes), or it ends
/// its object.
fn adds_nothing(part: &ValidPart) -> bool {
    (part.data.is_empty() && part.offset == 0) || part.offset + part.data.len() as u64 == part.size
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
        // Extending is the read: what is answered present was there to be kept.
        let (until_ms, held) = self
            .write_once(repo, move |tx, times| {
                let ids = ids.clone();
                Box::pin(async move {
                    let held =
                        objects::extend(tx, repo, &ids, times.until(), times.expired()).await?;
                    Ok((times.until_ms(), held))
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
            retained_until: Some(ts(until_ms)),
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
        // Finishing an upload is what frees `partial_bytes`, and a client asks
        // what is held before it sends the last part.
        let finishing = valid.wholes.is_empty()
            && !valid.parts.is_empty()
            && valid.parts.iter().all(adds_nothing);
        let read = self.pool.read(async |client| {
            let over = usage::over_quota(client, repo, &quota, finishing).await;
            let window = objects::retention(client).await;
            Ok((over?, window?))
        });
        let (over, window) = read.await.map_err(|error| self.failed(error))?;
        if let Some(limit) = over {
            self.metrics.refused(limit, repo);
            return Err(exhausted(limit, RETRY_AFTER_MS));
        }
        self.check_parts(repo, &caller.token_id, &valid).await?;
        // Every transaction below reads the clock later, and keeps at least
        // this long.
        let until_ms = retained_until_ms(self.clock.now_ms(), window);
        let stripe = usage::stripe_of(&caller.token_id);
        let ids: Vec<Vec<u8>> = valid
            .wholes
            .iter()
            .map(|object| object.id.as_bytes().to_vec())
            .collect();
        let asked: Vec<ObjectId> = valid.wholes.iter().map(|object| object.id).collect();
        let wholes: Vec<Arc<Verified>> = valid.wholes.into_iter().map(Arc::new).collect();
        // The whole objects' edges, and each assembled one's while the walk
        // could hold them: they are a fraction of a call's 3 MiB, and of its
        // byte bound.
        let mut decoded: HashMap<ObjectId, Vec<Edge>> = wholes
            .iter()
            .map(|object| (object.id, object.edges.clone()))
            .collect();
        let mut decoded_bytes = 0_usize;
        // Taken at the first object this call assembles, and held until what is
        // kept of them is walked.
        let mut place = None;
        let mut complete = self.put_wholes(repo, stripe, wholes).await?;
        let mut parts = Vec::with_capacity(valid.parts.len());
        for part in valid.parts {
            let id = part.id;
            let size = usize::try_from(part.size).unwrap_or(usize::MAX);
            let put = self
                .put_part(repo, &caller.token_id, Arc::new(part), &mut place)
                .await?;
            if let Some(found) = put.complete {
                complete.insert(id, found);
            }
            // An assembled object is walked as it was decoded, not read back.
            let mut put = put;
            if let Some(object) = put.assembled.take()
                && put.complete == Some(false)
                && decoded_bytes.saturating_add(size) <= WALK_BYTES as usize
            {
                decoded_bytes += size;
                decoded.insert(id, Arc::unwrap_or_clone(object).edges);
            }
            parts.push((id, put));
        }
        // After the parts, which may be what a whole object lacked.
        let incomplete: Vec<ObjectId> = complete
            .iter()
            .filter(|(_, complete)| !**complete)
            .map(|(id, _)| *id)
            .collect();
        let whole = self.complete_closures(repo, &incomplete, decoded).await?;
        drop(place);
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
            retained_until: Some(ts(until_ms)),
        })
    }

    /// Refuses a call whose parts cannot go together, before anything of it
    /// is stored.
    async fn check_parts(
        &self,
        repo: RepoId,
        token_id: &str,
        valid: &ValidPut,
    ) -> Result<(), Status> {
        if valid.parts.is_empty() {
            return Ok(());
        }
        let ids = sorted(&valid.parts.iter().map(|part| part.id).collect::<Vec<_>>());
        let read = self.pool.read(async |client| {
            let uploads = objects::upload_sizes(client, repo, token_id, &ids).await;
            let held = objects::held(client, repo, &ids).await;
            Ok((uploads?, held?))
        });
        let (uploads, mut held) = read.await.map_err(|error| self.failed(error))?;
        held.extend(valid.wholes.iter().map(|object| object.id));
        check_part_sizes(&valid.parts, &uploads, |id| held.contains(id))
    }

    /// Stores a call's whole objects in one segment of those the repository
    /// lacks, and answers each one's `complete` flag.
    async fn put_wholes(
        &self,
        repo: RepoId,
        stripe: i16,
        mut wholes: Vec<Arc<Verified>>,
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
            let absent: Arc<[Arc<Verified>]> = wholes
                .iter()
                .filter(|object| !held.contains(&object.id))
                .cloned()
                .collect();
            let lacked = absent.clone();
            let (bytes, below) = blocking(move || {
                let new: HashSet<ObjectId> = lacked.iter().map(|object| object.id).collect();
                let below: Vec<ObjectId> = lacked
                    .iter()
                    .flat_map(|object| &object.edges)
                    .map(|edge| edge.id)
                    .filter(|id| !new.contains(id))
                    .collect();
                let mut bytes = Vec::new();
                for object in &*lacked {
                    bytes.extend_from_slice(&object.encoding);
                }
                (bytes, sorted(&below))
            })
            .await?;
            let segment = if absent.is_empty() {
                None
            } else {
                Some(self.write_segment(repo, Bytes::from(bytes)).await?)
            };
            let settled = self
                .settle(repo, stripe, ids.clone(), absent, below.into(), segment)
                .await?;
            if let Some(complete) = settled {
                return Ok(complete);
            }
        }
        Err(unavailable(CONTENDED_AFTER_MS))
    }

    /// Commits the rows of `absent`, whose bytes are in `segment`, and keeps
    /// the call's other ids. `below` are what `absent` names outside itself.
    /// `None` when one of those other ids is no longer there.
    async fn settle(
        &self,
        repo: RepoId,
        stripe: i16,
        ids: Arc<[ObjectId]>,
        absent: Arc<[Arc<Verified>]>,
        below: Arc<[ObjectId]>,
        segment: Option<SegmentId>,
    ) -> Result<Option<HashMap<ObjectId, bool>>, Status> {
        let stored = self
            .write(repo, move |tx, times| {
                let (ids, absent, below) = (ids.clone(), absent.clone(), below.clone());
                Box::pin(async move {
                    let (known, generations) =
                        objects::children(tx, repo, &below, times.expired()).await?;
                    let decided = absent.clone();
                    let flags = blocking(move || batch_complete(&decided, &known)).await?;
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
                            let (until, now) = (times.until(), times.now());
                            objects::insert(tx, repo, segment, &rows, &generations, until, now)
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
                        objects::extend(tx, repo, &others, times.until(), times.expired()).await?;
                    if complete.len() != others.len() {
                        return Err(Fault::Again);
                    }
                    // Another call stored these first, perhaps before their
                    // children were there. What this one inserts above them
                    // is flagged by what it knows, so they are too.
                    let lost: Vec<ObjectId> = rows
                        .iter()
                        .filter(|row| row.complete && !inserted.contains(&row.object.id))
                        .map(|row| row.object.id)
                        .collect();
                    objects::set_complete(tx, repo, &lost).await?;
                    complete.extend(lost.into_iter().map(|id| (id, true)));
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
                            times.now(),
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
        let length = bytes.len();
        self.write_once(repo, move |tx, times| {
            Box::pin(async move {
                Ok(objects::pending_segment(tx, repo, segment, length, times.now()).await?)
            })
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
    /// with no transaction open. `decoded` are the objects the call put. What
    /// takes as long as the objects are wide runs on the blocking pool.
    pub(super) async fn complete_closures(
        &self,
        repo: RepoId,
        roots: &[ObjectId],
        decoded: HashMap<ObjectId, Vec<Edge>>,
    ) -> Result<HashSet<ObjectId>, Status> {
        if roots.is_empty() {
            return Ok(HashSet::new());
        }
        // With no place free in time, what was asked about answers as stored,
        // which is true of each, and a later call may find one.
        let Ok(place) = timeout(WALK_WAIT, self.walks.clone().acquire_owned()).await else {
            return Ok(HashSet::new());
        };
        // Never closed.
        let place = place.map_err(|_| unavailable(RETRY_AFTER_MS))?;
        let mut walking = Walking {
            walk: ClosureWalk::new(roots, Some(WALK_BUDGET)),
            decoded,
            bytes_left: WALK_BYTES,
            _place: place,
        };
        while let Some(ids) = walking.walk.wants() {
            let rows = self
                .reader
                .rows(repo, &ids)
                .await
                .map_err(|error| self.unread(error))?;
            let mut unread = HashMap::new();
            for (id, row) in &rows {
                if !row.complete
                    && !walking.decoded.contains_key(id)
                    && let Some(left) = walking.bytes_left.checked_sub(row.size)
                {
                    walking.bytes_left = left;
                    unread.insert(*id, *row);
                }
            }
            let read = self
                .reader
                .bytes(repo, &unread)
                .await
                .map_err(|error| self.unread(error))?;
            walking = blocking(move || {
                walking.feed(ids, &rows, &read);
                walking
            })
            .await?;
        }
        let whole: Arc<[ObjectId]> = blocking(move || sorted(&walking.walk.whole()))
            .await?
            .into();
        if !whole.is_empty() {
            let flagged = whole.clone();
            self.write_once(repo, move |tx, _| {
                let flagged = flagged.clone();
                Box::pin(async move { Ok(objects::set_complete(tx, repo, &flagged).await?) })
            })
            .await?;
        }
        Ok(whole.iter().copied().collect())
    }

    pub(super) fn unread(&self, error: ReadError) -> Status {
        match error {
            ReadError::Db(error) => self.failed(error),
            ReadError::Bucket(error) => bucket_failed(&error),
            ReadError::Task(error) => {
                tracing::error!(error = %error, "hashing objects failed");
                unavailable(RETRY_AFTER_MS)
            }
        }
    }
}

fn bucket_failed(error: &BucketError) -> Status {
    tracing::warn!(error = %error, "a request failed on the bucket");
    unavailable(RETRY_AFTER_MS)
}

/// `work` on the blocking pool: what takes as long as a caller's objects are
/// large or wide is not done on the runtime's threads.
pub(super) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Status> {
    tokio::task::spawn_blocking(work).await.map_err(|error| {
        tracing::error!(error = %error, "work on the blocking pool failed");
        unavailable(RETRY_AFTER_MS)
    })
}
