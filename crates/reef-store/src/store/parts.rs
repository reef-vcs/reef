//! Partial uploads: the parts of an object over 1 MiB, each caller's apart
//! (ADR 0127 decision 7; ADR 0129 decision 5).

use std::sync::Arc;

use hyper::body::Bytes;
use reef_store_core::errors::{exhausted, unavailable};
use reef_store_core::names::RepoId;
use reef_store_core::objects::{
    PartStep, ValidPart, Verified, batch_complete, part_step, verify_assembled,
};
use tonic::Status;

use super::objects::{CONTENDED_AFTER_MS, Times, blocking};
use super::write::Fault;
use super::{RETRY_AFTER_MS, Replica};
use crate::db::objects::{self, Upload};
use crate::db::usage;

/// What one part did.
pub(super) struct Put {
    /// How many bytes of the object the store holds for the caller.
    pub(super) received: u64,
    /// The object's `complete` flag, once the store holds it.
    pub(super) complete: Option<bool>,
}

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
        times: Times,
        part: Arc<ValidPart>,
    ) -> Result<Put, Status> {
        let token_id: Arc<str> = token_id.into();
        // Again when another call of this caller moved the upload meanwhile.
        for _ in 0..3 {
            match self.step(repo, &token_id, times, part.clone()).await? {
                Some(Stepped::Done(put)) => return Ok(put),
                Some(Stepped::Assemble) => {
                    if let Some(put) = self.assemble(repo, &token_id, times, &part).await? {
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
        times: Times,
        part: Arc<ValidPart>,
    ) -> Result<Option<Stepped>, Status> {
        let token_id = token_id.clone();
        self.write(repo, move |tx| {
            let (token_id, part) = (token_id.clone(), part.clone());
            Box::pin(async move {
                let id = part.id;
                // Held, whoever uploaded it: reporting it keeps it.
                let held = objects::stored(tx, repo, &[id]).await?;
                if let Some(row) = held.get(&id) {
                    let kept = objects::extend(tx, repo, &[id], times.until, times.expired).await?;
                    let complete = *kept.get(&id).ok_or(Fault::Again)?;
                    return Ok(Stepped::Done(Put {
                        received: u64::from(row.size),
                        complete: Some(complete),
                    }));
                }
                let upload = Upload {
                    repo,
                    token_id: &token_id,
                    id,
                };
                let existing = upload.lock(tx).await?;
                let received = match part_step(existing.as_ref(), &part)? {
                    PartStep::Probe { received } | PartStep::Ignore { received } => {
                        upload.extend(tx, times.until).await?;
                        received
                    }
                    PartStep::Append { received } => {
                        if existing.is_none() && !upload.start(tx, part.size, times.until).await? {
                            return Err(Fault::Again);
                        }
                        upload
                            .append(tx, part.offset, &part.data, times.until)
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
                }))
            })
        })
        .await
    }

    /// Completes the caller's upload with `part`: assembled and verified, then
    /// written as a segment of its own, then committed if the upload is as it
    /// was. `None` when it is not.
    async fn assemble(
        &self,
        repo: RepoId,
        token_id: &Arc<str>,
        times: Times,
        part: &Arc<ValidPart>,
    ) -> Result<Option<Put>, Status> {
        let Ok(_permit) = self.assemblies.try_acquire() else {
            self.metrics.refused("assemblies");
            return Err(exhausted("assemblies", RETRY_AFTER_MS));
        };
        let id = part.id;
        let upload = Upload { repo, token_id, id };
        let mut bytes = self
            .pool
            .read(async |client| upload.bytes(client).await)
            .await
            .map_err(|error| self.failed(error))?;
        let held = bytes.len() as u64;
        bytes.extend_from_slice(&part.data);
        if bytes.len() as u64 != part.size {
            return Ok(None);
        }
        let verified = match blocking(move || verify_assembled(id, &bytes)).await? {
            Ok(verified) => Arc::new(verified),
            Err(refused) => {
                // Nothing of the object is kept.
                self.discard(repo, token_id, id).await?;
                return Err(refused);
            }
        };
        let segment = self
            .write_segment(repo, Bytes::from_owner(verified.encoding.clone()))
            .await?;
        let token_id = token_id.clone();
        let size = part.size;
        let committed = self
            .write(repo, move |tx| {
                let (token_id, verified) = (token_id.clone(), verified.clone());
                Box::pin(async move {
                    let upload = Upload {
                        repo,
                        token_id: &token_id,
                        id,
                    };
                    let existing = upload.lock(tx).await?;
                    if existing.is_none_or(|partial| partial.received != held) {
                        objects::settle_segment(tx, repo, segment, 0, 0, times.now).await?;
                        return Ok(None);
                    }
                    let mut below: Vec<_> = verified.edges.iter().map(|edge| edge.id).collect();
                    below.sort_unstable();
                    below.dedup();
                    let known = objects::children(tx, repo, &below, times.expired).await?;
                    let one: &[Verified] = std::slice::from_ref(&*verified);
                    let mut complete = batch_complete(one, &known) == [true];
                    let row = objects::New {
                        object: &verified,
                        offset: 0,
                        complete,
                    };
                    let inserted =
                        objects::insert(tx, repo, segment, &[row], times.until, times.now).await?;
                    // Another caller's upload, or a whole object, got here first.
                    let mut added = usage::Usage::default();
                    if inserted.contains(&id) {
                        added.objects = 1;
                        added.bytes = i64::try_from(verified.encoding.len()).unwrap_or(i64::MAX);
                        added.edge_bytes =
                            i64::try_from(verified.edges.len() * reef_objects::ID_LEN)
                                .unwrap_or(i64::MAX);
                    } else {
                        let kept =
                            objects::extend(tx, repo, &[id], times.until, times.expired).await?;
                        complete = *kept.get(&id).ok_or(Fault::Again)?;
                    }
                    objects::settle_segment(
                        tx,
                        repo,
                        segment,
                        inserted.len(),
                        added.bytes,
                        times.now,
                    )
                    .await?;
                    let deleted = upload.delete(tx).await?;
                    let change = usage::Usage {
                        partial_bytes: -i64::try_from(deleted).unwrap_or(i64::MAX),
                        ..added
                    };
                    usage::add(tx, repo, usage::stripe_of(&token_id), change).await?;
                    Ok(Some((complete, added)))
                })
            })
            .await?;
        Ok(committed.flatten().map(|(complete, added)| {
            self.counted(added);
            Put {
                received: size,
                complete: Some(complete),
            }
        }))
    }

    /// Drops the caller's upload of `id`.
    async fn discard(
        &self,
        repo: RepoId,
        token_id: &Arc<str>,
        id: reef_objects::ObjectId,
    ) -> Result<(), Status> {
        let token_id = token_id.clone();
        self.write_once(repo, move |tx| {
            let token_id = token_id.clone();
            Box::pin(async move {
                let upload = Upload {
                    repo,
                    token_id: &token_id,
                    id,
                };
                let deleted = upload.delete(tx).await?;
                let change = usage::Usage {
                    partial_bytes: -i64::try_from(deleted).unwrap_or(i64::MAX),
                    ..usage::Usage::default()
                };
                usage::add(tx, repo, usage::stripe_of(&token_id), change).await?;
                Ok(())
            })
        })
        .await
    }
}
