//! `CheckObjects`, `ConfirmObjects` and `PutObjects` (ADR 0127 decisions 6
//! and 7).

use reef_api::store::v1;
use reef_api::store::v1::object_service_client::ObjectServiceClient;
use reef_objects::ObjectId;
use tonic::Code;

use crate::client::Repository;
use crate::error::SyncError;
use crate::position::Position;
use crate::retry::Backoff;

/// What a store says it holds of one object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectState {
    /// Not stored.
    Missing,
    /// Stored, with part of what it references absent.
    Present,
    /// Stored with everything it references.
    Complete,
}

fn object_state(state: i32) -> Result<ObjectState, SyncError> {
    match v1::ObjectState::try_from(state) {
        Ok(v1::ObjectState::Missing) => Ok(ObjectState::Missing),
        Ok(v1::ObjectState::Present) => Ok(ObjectState::Present),
        Ok(v1::ObjectState::Complete) => Ok(ObjectState::Complete),
        _ => Err(SyncError::Protocol(format!(
            "{state} is not the state of an object"
        ))),
    }
}

/// What keeps an object on a store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectHold {
    /// Not stored.
    Missing,
    /// Stored, with no promise beyond its retention time.
    Temporary,
    /// The store keeps it fetchable until the later of one retention window
    /// after this answer and one after the last ref stops reaching it.
    Anchored,
}

fn object_hold(hold: i32) -> Result<ObjectHold, SyncError> {
    match v1::ObjectHold::try_from(hold) {
        Ok(v1::ObjectHold::None) => Ok(ObjectHold::Missing),
        Ok(v1::ObjectHold::Temporary) => Ok(ObjectHold::Temporary),
        Ok(v1::ObjectHold::Anchored) => Ok(ObjectHold::Anchored),
        _ => Err(SyncError::Protocol(format!(
            "{hold} is not the hold on an object"
        ))),
    }
}

/// A store's answer about what holds some objects.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Confirmation {
    /// One hold per id asked about, in order.
    pub holds: Vec<ObjectHold>,
    /// Where the store was at its first answer: the epoch of every answer,
    /// and a sequence no later one is behind.
    pub position: Position,
}

/// The state of an object the store has just been sent.
fn stored_state(state: i32) -> Result<ObjectState, SyncError> {
    match object_state(state)? {
        ObjectState::Missing => Err(SyncError::Protocol(
            "an object the store accepted is missing".to_owned(),
        )),
        state => Ok(state),
    }
}

impl Repository {
    /// The state of each of `ids`, in order, asked in as many calls as the
    /// store's limit needs.
    pub async fn check_objects(&self, ids: &[ObjectId]) -> Result<Vec<ObjectState>, SyncError> {
        let mut states = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(self.limits().max_check_ids) {
            let request = v1::CheckObjectsRequest {
                repository: self.id().to_owned(),
                ids: chunk.iter().map(|id| id.as_bytes().to_vec()).collect(),
            };
            let answer = self
                .connection()
                .unary(request, |channel, request| async move {
                    ObjectServiceClient::new(channel)
                        .check_objects(request)
                        .await
                })
                .await?;
            if answer.states.len() != chunk.len() {
                return Err(SyncError::Protocol(format!(
                    "{} states for {} ids",
                    answer.states.len(),
                    chunk.len()
                )));
            }
            for state in answer.states {
                states.push(object_state(state)?);
            }
        }
        Ok(states)
    }

    /// What keeps each of `ids` on the store, asked in as many calls as the
    /// store's limit needs. `None` when the store cannot say, being older
    /// than the question or not serving it yet: remove nothing then.
    pub async fn confirm_objects(
        &self,
        ids: &[ObjectId],
    ) -> Result<Option<Confirmation>, SyncError> {
        let mut holds = Vec::with_capacity(ids.len());
        let mut first = None;
        let mut rest = ids;
        loop {
            let (chunk, after) = rest.split_at(rest.len().min(self.limits().max_check_ids));
            rest = after;
            let request = v1::ConfirmObjectsRequest {
                repository: self.id().to_owned(),
                ids: chunk.iter().map(|id| id.as_bytes().to_vec()).collect(),
            };
            let asked = self
                .connection()
                .retried(
                    &mut Backoff::new(),
                    request,
                    |channel, request| async move {
                        ObjectServiceClient::new(channel)
                            .confirm_objects(request)
                            .await
                    },
                    || self.saved(),
                )
                .await;
            let (sent, answer) = match asked {
                Err(SyncError::Refused(refusal)) if refusal.code == Code::Unimplemented => {
                    return Ok(None);
                }
                asked => asked?,
            };
            if answer.holds.len() != chunk.len() {
                return Err(SyncError::Protocol(format!(
                    "{} holds for {} ids",
                    answer.holds.len(),
                    chunk.len()
                )));
            }
            let position = Position {
                epoch: answer.epoch,
                sequence: answer.head_sequence,
            };
            self.accept(sent, position)?;
            // The saved position can be reset between two calls, and then
            // passes an answer of another epoch.
            let first = *first.get_or_insert(position);
            Position::check(Some(first), position)?;
            for hold in answer.holds {
                holds.push(object_hold(hold)?);
            }
            if rest.is_empty() {
                return Ok(Some(Confirmation {
                    holds,
                    position: first,
                }));
            }
        }
    }

    /// Uploads `objects`, canonical encodings, in order and within the
    /// store's limits, one over the part limit in parts. Answers
    /// [`ObjectState::Present`] or [`ObjectState::Complete`] for each.
    ///
    /// The order is kept: an object the store receives before what it
    /// references is `Present`, not `Complete`.
    pub async fn put_objects(&self, objects: &[Vec<u8>]) -> Result<Vec<ObjectState>, SyncError> {
        let limits = self.limits();
        if let Some(object) = objects
            .iter()
            .find(|object| object.len() > limits.max_object_bytes)
        {
            return Err(SyncError::Invalid(format!(
                "an object of {} bytes is over the store's {}",
                object.len(),
                limits.max_object_bytes
            )));
        }
        let mut states = Vec::with_capacity(objects.len());
        let mut batch: Vec<&Vec<u8>> = Vec::new();
        let mut bytes = 0;
        for object in objects {
            let whole = object.len() <= limits.max_part_bytes;
            let full = batch.len() == limits.max_batch_entries
                || bytes + object.len() > limits.max_batch_bytes;
            if !batch.is_empty() && (full || !whole) {
                states.extend(self.put_whole(&batch).await?);
                batch.clear();
                bytes = 0;
            }
            if whole {
                batch.push(object);
                bytes += object.len();
            } else {
                states.push(self.put_in_parts(object).await?);
            }
        }
        if !batch.is_empty() {
            states.extend(self.put_whole(&batch).await?);
        }
        Ok(states)
    }

    async fn put(
        &self,
        backoff: &mut Backoff,
        request: v1::PutObjectsRequest,
    ) -> Result<v1::PutObjectsResponse, SyncError> {
        let ((), answer) = self
            .connection()
            .retried(
                backoff,
                request,
                |channel, request| async move {
                    ObjectServiceClient::new(channel).put_objects(request).await
                },
                || Ok(()),
            )
            .await?;
        Ok(answer)
    }

    async fn put_whole(&self, batch: &[&Vec<u8>]) -> Result<Vec<ObjectState>, SyncError> {
        let request = v1::PutObjectsRequest {
            repository: self.id().to_owned(),
            objects: batch.iter().map(|object| (*object).clone()).collect(),
            parts: Vec::new(),
        };
        let answer = self.put(&mut Backoff::new(), request).await?;
        let ids_match = answer.ids.len() == batch.len()
            && answer
                .ids
                .iter()
                .zip(batch)
                .all(|(id, object)| id.as_slice() == ObjectId::of(object).as_bytes());
        if !ids_match || answer.states.len() != batch.len() {
            return Err(SyncError::Protocol(
                "PutObjects did not answer for the objects sent".to_owned(),
            ));
        }
        answer.states.into_iter().map(stored_state).collect()
    }

    /// Sends one large object part by part, resuming where the store says it
    /// is. Only bytes past the most it has held are progress, so that a store
    /// that forgets what it was sent is given up on.
    async fn put_in_parts(&self, object: &[u8]) -> Result<ObjectState, SyncError> {
        let id = ObjectId::of(object);
        let size = object.len();
        let part_bytes = self.limits().max_part_bytes;
        let mut backoff = Backoff::new();
        // An empty part at offset 0 asks what the store holds.
        let mut offset = 0;
        let mut data = Vec::new();
        let mut most = None;
        loop {
            let request = v1::PutObjectsRequest {
                repository: self.id().to_owned(),
                objects: Vec::new(),
                parts: vec![v1::ObjectPart {
                    id: id.as_bytes().to_vec(),
                    size: size as u64,
                    offset: offset as u64,
                    data,
                    complete: false,
                }],
            };
            let answer = self.put(&mut backoff, request).await?;
            let result = match answer.parts.as_slice() {
                [result] if result.id.as_slice() == id.as_bytes() => result,
                _ => {
                    return Err(SyncError::Protocol(
                        "PutObjects did not answer for the part sent".to_owned(),
                    ));
                }
            };
            let received = usize::try_from(result.received)
                .ok()
                .filter(|received| *received <= size)
                .ok_or_else(|| {
                    SyncError::Protocol(format!(
                        "the store says it holds {} bytes of an object of {size}",
                        result.received
                    ))
                })?;
            if result.state != i32::from(v1::ObjectState::Unspecified) {
                return if received == size {
                    stored_state(result.state)
                } else {
                    Err(SyncError::Protocol(
                        "the store called a partly sent object stored".to_owned(),
                    ))
                };
            }
            if received == size || received % part_bytes != 0 {
                return Err(SyncError::Protocol(format!(
                    "the store's partial upload holds {received} bytes of {size}"
                )));
            }
            match most {
                Some(most) if received <= most => {
                    if !backoff.wait(None).await {
                        return Err(SyncError::NoProgress(
                            "a partial upload never grew".to_owned(),
                        ));
                    }
                }
                Some(_) => backoff.progressed(),
                None => {}
            }
            most = most.max(Some(received));
            offset = received;
            data = object[offset..size.min(offset + part_bytes)].to_vec();
        }
    }
}
