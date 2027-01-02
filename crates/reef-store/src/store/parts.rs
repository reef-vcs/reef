//! Partial uploads: the parts of an object over 1 MiB, each caller's apart
//! (ADR 0127 decision 7; ADR 0129 decision 5).

use std::sync::Arc;

use hyper::body::Bytes;
use reef_objects::ObjectId;
use reef_store_core::errors::{exhausted, unavailable};
use reef_store_core::names::RepoId;
use reef_store_core::objects::{
    PartStep, ValidPart, Verified, batch_complete, part_step, verify_assembled,
};
use tokio::sync::OwnedSemaphorePermit;
use tokio_postgres::{GenericClient, Transaction};
use tonic::Status;

use super::objects::{CONTENDED_AFTER_MS, blocking};
use super::write::{Fault, Times};
use super::{RETRY_AFTER_MS, Replica};
use crate::db::objects::{self, Upload};
use crate::db::{DbError, usage};
use crate::segment::SegmentId;

/// A completed upload whose bytes are in `segment`, to be committed.
struct Assembled<'a> {
    upload: Upload<'a>,
    verified: Arc<Verified>,
    /// What the object names, sorted.
    below: Arc<[ObjectId]>,
    segment: SegmentId,
}

impl Assembled<'_> {
    /// The object's `complete` flag and what it added to the counters; `None`
    /// when the upload is gone, and the segment is left dead. What the upload
    /// holds by now does not matter: the bytes were verified against the id.
    async fn commit(
        self,
        tx: &Transaction<'_>,
        times: &Times,
    ) -> Result<Option<(bool, usage::Usage)>, Fault> {
        let Self {
            upload,
            verified,
            below,
            segment,
        } = self;
        let (repo, id) = (upload.repo, upload.id);
        let existing = upload.lock(tx).await?;
        if existing.is_none() {
            objects::settle_segment(tx, repo, segment, 0, 0, times.now()).await?;
            return Ok(None);
        }
        let (known, generations) = objects::children(tx, repo, &below, times.expired()).await?;
        let decided = verified.clone();
        let computed =
            blocking(move || batch_complete(std::slice::from_ref(&decided), &known) == [true])
                .await?;
        let mut complete = computed;
        let row = objects::New {
            object: &verified,
            offset: 0,
            complete,
        };
        let (until, now) = (times.until(), times.now());
        let inserted = objects::insert(tx, repo, segment, &[row], &generations, until, now).await?;
        // Another caller's upload, or a whole object, got here first.
        let mut added = usage::Usage::default();
        if inserted.contains(&id) {
            added.objects = 1;
            added.bytes = i64::try_from(verified.encoding.len()).unwrap_or(i64::MAX);
            added.edge_bytes =
                i64::try_from(verified.edges.len() * reef_objects::ID_LEN).unwrap_or(i64::MAX);
        } else {
            let kept = objects::extend(tx, repo, &[id], times.until(), times.expired()).await?;
            complete = *kept.get(&id).ok_or(Fault::Again)?;
            if computed && !complete {
                objects::set_complete(tx, repo, &[id]).await?;
                complete = true;
            }
        }
        objects::settle_segment(tx, repo, segment, inserted.len(), added.bytes, times.now())
            .await?;
        drop_upload(tx, upload).await?;
        usage::add(tx, repo, usage::stripe_of(upload.token_id), added).await?;
        Ok(Some((complete, added)))
    }
}

/// What one part did.
pub(super) struct Put {
    /// How many bytes of the object the store holds for the caller.
    pub(super) received: u64,
    /// The object's `complete` flag, once the store holds it.
    pub(super) complete: Option<bool>,
    /// The object, where this call assembled and decoded it.
    pub(super) assembled: Option<Arc<Verified>>,
}

/// A call's place among the assemblies, once it has one. It assembles one
/// object at a time, and lasts until what the call keeps of them is walked.
pub(super) type Place = Option<Arc<OwnedSemaphorePermit>>;

/// What a part's first transaction found.
enum Stepped {
    Done(Put),
    /// The part is the last one.
    Assemble,
}

impl Replica {
    /// Applies one part, as [`part_step`] decides.
    pub(super) async fn put_part(
        &self,
        repo: RepoId,
        token_id: &str,
        part: Arc<ValidPart>,
        place: &mut Place,
    ) -> Result<Put, Status> {
        let token_id: Arc<str> = token_id.into();
        // Again when another call of this caller moved the upload meanwhile.
        for _ in 0..3 {
            match self.step(repo, &token_id, part.clone()).await? {
                Some(Stepped::Done(put)) => return Ok(put),
                Some(Stepped::Assemble) => {
                    if let Some(put) = self.assemble(repo, &token_id, &part, place).await? {
                        return Ok(put);
                    }
                }
                None => {}
            }
        }
        Err(unavailable(CONTENDED_AFTER_MS))
    }

    /// Everything a part does but complete its object, in one transaction.
    async fn step(
        &self,
        repo: RepoId,
        token_id: &Arc<str>,
        part: Arc<ValidPart>,
    ) -> Result<Option<Stepped>, Status> {
        let token_id = token_id.clone();
        self.write(repo, move |tx, times| {
            let (token_id, part) = (token_id.clone(), part.clone());
            Box::pin(async move {
                let id = part.id;
                let upload = Upload {
                    repo,
                    token_id: &token_id,
                    id,
                };
                // The upload's row before any object's, as a completing part
                // takes them.
                let existing = upload.lock(tx).await?;
                // Held, whoever uploaded it: reporting it keeps it, and what
                // this caller had of it is of no more use.
                let held = objects::stored(tx, repo, &[id]).await?;
                if let Some(row) = held.get(&id) {
                    let kept =
                        objects::extend(tx, repo, &[id], times.until(), times.expired()).await?;
                    let complete = *kept.get(&id).ok_or(Fault::Again)?;
                    if existing.is_some() {
                        drop_upload(tx, upload).await?;
                    }
                    return Ok(Stepped::Done(Put {
                        received: u64::from(row.size),
                        complete: Some(complete),
                        assembled: None,
                    }));
                }
                let received = match part_step(existing.as_ref(), &part)? {
                    PartStep::Probe { received } | PartStep::Ignore { received } => {
                        upload.extend(tx, times.until()).await?;
                        received
                    }
                    PartStep::Append { received } => {
                        if existing.is_none() && !upload.start(tx, part.size, times.until()).await?
                        {
                            return Err(Fault::Again);
                        }
                        upload
                            .append(tx, part.offset, &part.data, times.until())
                            .await?;
                        let added = usage::Usage {
                            partial_bytes: i64::try_from(part.data.len()).unwrap_or(i64::MAX),
                            ..usage::Usage::default()
                        };
                        usage::add(tx, repo, usage::stripe_of(&token_id), added).await?;
                        received
                    }
                    PartStep::Complete => return Ok(Stepped::Assemble),
                };
                Ok(Stepped::Done(Put {
                    received,
                    complete: None,
                    assembled: None,
                }))
            })
        })
        .await
    }

    /// Completes the caller's upload with `part`: assembled and verified, then
    /// written as a segment of its own, then committed if the upload is still
    /// there. `None` when it is not.
    async fn assemble(
        &self,
        repo: RepoId,
        token_id: &Arc<str>,
        part: &Arc<ValidPart>,
        held: &mut Place,
    ) -> Result<Option<Put>, Status> {
        let place = if let Some(place) = held {
            place.clone()
        } else {
            let Ok(place) = self.assemblies.clone().try_acquire_owned() else {
                self.metrics.refused("assemblies", repo);
                return Err(exhausted("assemblies", RETRY_AFTER_MS));
            };
            held.insert(Arc::new(place)).clone()
        };
        // Hashing and the commit go on when the caller hangs up, so each holds
        // the place too.
        let id = part.id;
        let upload = Upload { repo, token_id, id };
        let mut bytes = self
            .pool
            .read(async |client| upload.bytes(client).await)
            .await
            .map_err(|error| self.failed(error))?;
        bytes.extend_from_slice(&part.data);
        if bytes.len() as u64 != part.size {
            return Ok(None);
        }
        let hashing = place.clone();
        let verify = move || {
            let _place = hashing;
            verify_assembled(id, &bytes)
        };
        let verified = match blocking(verify).await? {
            Ok(verified) => Arc::new(verified),
            Err(refused) => {
                // Nothing of the object is kept.
                self.discard(repo, token_id, id).await?;
                return Err(refused);
            }
        };
        let named = verified.clone();
        let below: Arc<[ObjectId]> = blocking(move || {
            let mut below: Vec<_> = named.edges.iter().map(|edge| edge.id).collect();
            below.sort_unstable();
            below.dedup();
            below.into()
        })
        .await?;
        let segment = self
            .write_segment(repo, Bytes::from_owner(verified.encoding.clone()))
            .await?;
        let token_id = token_id.clone();
        let size = part.size;
        let assembled = verified.clone();
        let committed = self
            .write(repo, move |tx, times| {
                let (token_id, verified, below) =
                    (token_id.clone(), verified.clone(), below.clone());
                let place = place.clone();
                Box::pin(async move {
                    let _place = place;
                    let upload = Upload {
                        repo,
                        token_id: &token_id,
                        id,
                    };
                    let assembled = Assembled {
                        upload,
                        verified,
                        below,
                        segment,
                    };
                    assembled.commit(tx, times).await
                })
            })
            .await?;
        Ok(committed.flatten().map(|(complete, added)| {
            self.counted(added);
            Put {
                received: size,
                complete: Some(complete),
                assembled: Some(assembled),
            }
        }))
    }

    /// Drops the caller's upload of `id`.
    async fn discard(&self, repo: RepoId, token_id: &Arc<str>, id: ObjectId) -> Result<(), Status> {
        let token_id = token_id.clone();
        self.write_once(repo, move |tx, _| {
            let token_id = token_id.clone();
            Box::pin(async move {
                let upload = Upload {
                    repo,
                    token_id: &token_id,
                    id,
                };
                Ok(drop_upload(tx, upload).await?)
            })
        })
        .await
    }
}

/// Removes `upload` and stops counting its bytes.
async fn drop_upload(client: &impl GenericClient, upload: Upload<'_>) -> Result<(), DbError> {
    let deleted = upload.delete(client).await?;
    let change = usage::Usage {
        partial_bytes: -i64::try_from(deleted).unwrap_or(i64::MAX),
        ..usage::Usage::default()
    };
    usage::add(
        client,
        upload.repo,
        usage::stripe_of(upload.token_id),
        change,
    )
    .await
}
