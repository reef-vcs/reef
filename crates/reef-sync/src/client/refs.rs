//! `ListRefs` and `UpdateRefs` (ADR 0127 decisions 9 and 12).

use std::collections::{BTreeMap, BTreeSet, HashSet};

use reef_api::store::v1;
use reef_api::store::v1::ref_service_client::RefServiceClient;
use reef_objects::ObjectId;
use reef_store_core::names::{RefKey, parse_object_id};
use reef_store_core::refs::validate_update_refs;
use tonic::{Code, Status};

use crate::client::log::check_operation;
use crate::client::{Repository, count_page};
use crate::error::SyncError;
use crate::position::Position;
use crate::retry::{Backoff, refused_certificate, retryable, transport, unanchored_limit};

/// The most refs one listing returns.
const MAX_LISTED_REFS: usize = 1_000_000;

/// A ref as the store holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreRef {
    /// The ref.
    pub key: RefKey,
    /// The commit it names.
    pub commit: ObjectId,
    /// Its visibility.
    pub visibility: v1::Visibility,
    /// The identity that created it; empty when the store has none.
    pub owner_identity_id: String,
    /// The token that created it.
    pub owner_token_id: String,
    /// The store sequence that last wrote it.
    pub updated_sequence: u64,
}

/// A listing of refs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefList {
    /// Where the log was at the first page: a reader that follows the log
    /// from here misses no later change.
    pub position: Position,
    /// The refs.
    pub refs: Vec<StoreRef>,
}

/// One compare-and-swap of a ref.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefUpdate {
    /// The ref.
    pub key: RefKey,
    /// The commit it must name now; `None`: it must not exist.
    pub expected: Option<ObjectId>,
    /// The commit it is to name; `None` deletes it.
    pub new: Option<ObjectId>,
    /// A change ref's visibility; unspecified keeps it.
    pub visibility: v1::Visibility,
}

/// What an `UpdateRefs` did.
#[derive(Clone, Debug, PartialEq)]
pub struct Updated {
    /// The store operation that applied the updates; `None` when the store
    /// recorded nothing because nothing needed changing. It is also `None`
    /// when an answer was lost, a resend found everything done, and the log
    /// did not show the operation that did it.
    ///
    /// The operation can have been found in the log after the answer was
    /// lost. A later operation can then have moved a ref again, and another
    /// writer's identical update is indistinguishable from this one.
    pub operation: Option<v1::StoreOperation>,
    /// The store's epoch in the answer, or in the log, that showed the
    /// updates applied.
    pub epoch: u64,
}

fn hex(id: Option<ObjectId>) -> String {
    id.map(|id| id.hex()).unwrap_or_default()
}

impl RefUpdate {
    fn wire(&self) -> v1::RefUpdate {
        v1::RefUpdate {
            r#ref: Some(self.key.wire()),
            expected_commit_id: hex(self.expected),
            new_commit_id: hex(self.new),
            visibility: self.visibility.into(),
        }
    }

    /// Whether `change` is what applying this update records.
    fn records(&self, change: &v1::RefChange) -> bool {
        let visibility = matches!(self.key, RefKey::Bookmark(_))
            || self.new.is_none()
            || self.visibility == v1::Visibility::Unspecified
            || change.visibility == i32::from(self.visibility);
        change.old_commit_id == hex(self.expected)
            && change.new_commit_id == hex(self.new)
            && visibility
    }
}

/// What the log after a call's start says about the call.
enum Found {
    /// This operation applied it.
    Applied(Box<v1::StoreOperation>),
    /// Other operations moved these refs of it.
    Moved(Vec<String>),
    /// No operation names any of its refs.
    Nothing,
}

/// Whether applying `update` changes something, so that the operation that
/// applied it must name it: it moves a ref, or it names a visibility for a
/// change ref, which the ref may not have.
fn changes(update: &RefUpdate) -> bool {
    update.expected != update.new
        || matches!(update.key, RefKey::ChangeId(_))
            && update.new.is_some()
            && update.visibility != v1::Visibility::Unspecified
}

/// Judges the operations recorded since a call was first sent.
///
/// An operation applied the call when everything it changed is one of the
/// call's updates and every update that changes something is among its
/// changes. An update that changes nothing may be absent: a store need not
/// record it.
fn find(updates: &[RefUpdate], operations: Vec<v1::StoreOperation>) -> Found {
    let by_key: BTreeMap<&RefKey, &RefUpdate> =
        updates.iter().map(|update| (&update.key, update)).collect();
    let changing = updates.iter().filter(|update| changes(update)).count();
    let mut touched = BTreeSet::new();
    for operation in operations {
        let mut ours = !operation.ref_changes.is_empty()
            && operation.kind == i32::from(v1::StoreOperationKind::Refs);
        let mut moved = BTreeSet::new();
        for change in &operation.ref_changes {
            let key = change.r#ref.as_ref().and_then(RefKey::from_wire);
            match key.as_ref().and_then(|key| by_key.get(key)) {
                Some(update) => {
                    touched.insert(update.key.label());
                    if !update.records(change) {
                        ours = false;
                    } else if changes(update) {
                        moved.insert(&update.key);
                    }
                }
                None => ours = false,
            }
        }
        if ours && moved.len() == changing {
            return Found::Applied(Box::new(operation));
        }
    }
    if touched.is_empty() {
        Found::Nothing
    } else {
        Found::Moved(touched.into_iter().collect())
    }
}

/// Whether `status` says the request was not applied: the store said so, or
/// its certificate was refused and nothing was sent.
fn refused(status: &Status) -> bool {
    if transport(status) {
        return refused_certificate(status).is_some();
    }
    unanchored_limit(status).is_some()
        || matches!(
            status.code(),
            Code::InvalidArgument
                | Code::NotFound
                | Code::AlreadyExists
                | Code::PermissionDenied
                | Code::FailedPrecondition
                | Code::Unimplemented
                | Code::Unauthenticated
        )
}

/// What the caller is told of `error` once a request that the store may have
/// applied has gone out. Nothing here may read as "not applied" unless the
/// store or its log showed it.
fn unknown(error: SyncError) -> SyncError {
    match error {
        SyncError::StoreRestored { .. }
        | SyncError::StoreRolledBack { .. }
        | SyncError::RefMoved { .. }
        | SyncError::UnsavedUpdate { .. } => error,
        cause => SyncError::OutcomeUnknown {
            cause: Box::new(cause),
        },
    }
}

/// Lets a listing of the log go on while the call's budget lasts.
fn within(backoff: &mut Backoff) -> Result<(), SyncError> {
    if backoff.spent() {
        return Err(SyncError::NoProgress(
            "the operation log did not end in time".to_owned(),
        ));
    }
    Ok(())
}

fn store_ref(state: v1::RefState) -> Result<StoreRef, SyncError> {
    let broken = |what: &str| SyncError::Protocol(format!("a listed ref {what}"));
    let key = state
        .r#ref
        .as_ref()
        .and_then(RefKey::from_wire)
        .ok_or_else(|| broken("has no valid name"))?;
    let commit = parse_object_id(&state.commit_id).ok_or_else(|| broken("names no commit id"))?;
    let visibility = match v1::Visibility::try_from(state.visibility) {
        Ok(v1::Visibility::Unspecified) | Err(_) => return Err(broken("has no visibility")),
        Ok(visibility) => visibility,
    };
    Ok(StoreRef {
        key,
        commit,
        visibility,
        owner_identity_id: state.owner_identity_id,
        owner_token_id: state.owner_token_id,
        updated_sequence: state.updated_sequence,
    })
}

impl Repository {
    /// The bookmarks in `bookmarks` and the change refs in `change_ids`; with
    /// both empty, every ref.
    ///
    /// The listing is read whole: one of more than 1,000,000 refs or 256 MiB
    /// fails and returns nothing. There is no `after_sequence` for refs, so a
    /// caller of a repository that large names the refs it wants.
    pub async fn list_refs(
        &self,
        bookmarks: &[String],
        change_ids: &[String],
    ) -> Result<RefList, SyncError> {
        let filtered = !bookmarks.is_empty() || !change_ids.is_empty();
        let mut request = v1::ListRefsRequest {
            repository: self.id().to_owned(),
            bookmarks: bookmarks.to_vec(),
            change_ids: change_ids.to_vec(),
            page_size: 1000,
            page_token: String::new(),
        };
        let mut refs = Vec::new();
        let mut seen = HashSet::new();
        let mut first = None;
        let mut held = 0;
        loop {
            let (sent, answer) = self
                .connection()
                .retried(
                    &mut Backoff::new(),
                    request.clone(),
                    |channel, request| async move {
                        RefServiceClient::new(channel).list_refs(request).await
                    },
                    || self.saved(),
                )
                .await?;
            let position = Position {
                epoch: answer.epoch,
                sequence: answer.head_sequence,
            };
            self.accept(sent, position)?;
            count_page(&mut held, &answer)?;
            let position = *first.get_or_insert(position);
            let empty = answer.refs.is_empty();
            for state in answer.refs {
                let found = store_ref(state)?;
                let asked = match &found.key {
                    RefKey::Bookmark(name) => bookmarks.contains(name),
                    RefKey::ChangeId(id) => change_ids.contains(id),
                };
                if filtered && !asked || !seen.insert(found.key.clone()) {
                    return Err(SyncError::Protocol(format!(
                        "the store listed {} unasked or twice",
                        found.key.kind()
                    )));
                }
                refs.push(found);
            }
            if answer.next_page_token.is_empty() {
                return Ok(RefList { position, refs });
            }
            if empty || refs.len() >= MAX_LISTED_REFS {
                return Err(SyncError::Protocol(
                    "the listing of refs does not end".to_owned(),
                ));
            }
            request.page_token = answer.next_page_token;
        }
    }

    /// Applies `updates` atomically.
    ///
    /// When a request gets no usable answer, the repository's head is asked,
    /// and then the store's log is read from where it was before the first
    /// request. If an operation there applied these updates, that is the
    /// answer, even if a later operation moved a ref again. Only a log that
    /// reaches the head says more: if another operation there moved one of
    /// these refs, the answer is [`SyncError::RefMoved`] and nothing is sent
    /// again, and if none names them the request is sent again. A log that
    /// stops short of the head is read again while the call's budget lasts.
    ///
    /// Once a request has gone out that the store did not refuse, every
    /// failure is [`SyncError::OutcomeUnknown`], except
    /// [`SyncError::StoreRestored`], [`SyncError::StoreRolledBack`],
    /// [`SyncError::RefMoved`] and [`SyncError::UnsavedUpdate`].
    ///
    /// One case stays open: a first request still on its way when the log is
    /// read can arrive later, and then apply over a ref that has since come
    /// back to the commit it expects.
    pub async fn update_refs(
        &self,
        updates: &[RefUpdate],
        description: &str,
        agent: &str,
    ) -> Result<Updated, SyncError> {
        let request = v1::UpdateRefsRequest {
            repository: self.id().to_owned(),
            updates: updates.iter().map(RefUpdate::wire).collect(),
            description: description.to_owned(),
            agent: agent.to_owned(),
        };
        validate_update_refs(request.clone())
            .map_err(|status| SyncError::Invalid(status.message().to_owned()))?;
        let start = self.info().await?.position;
        // Set once a request has gone without a usable answer: from then on
        // it may have been applied.
        let mut backoff: Option<Backoff> = None;
        loop {
            let sent = match self.saved() {
                Ok(sent) => sent,
                Err(error) if backoff.is_some() => return Err(unknown(error)),
                Err(error) => return Err(error),
            };
            let answer = self
                .connection()
                .attempt(request.clone(), |channel, request| async move {
                    RefServiceClient::new(channel).update_refs(request).await
                })
                .await;
            let status = match answer {
                Ok(answer) => {
                    let answered = self.updated(updates, sent, answer).map_err(unknown)?;
                    return match (&answered.operation, &mut backoff) {
                        (None, Some(backoff)) => self.done_by(start, updates, backoff).await,
                        _ => Ok(answered),
                    };
                }
                Err(status) => status,
            };
            if backoff.is_none() && refused(&status) {
                return Err(SyncError::from_status(&status, self.scrub()));
            }
            let backoff = backoff.get_or_insert_with(Backoff::new);
            // A request still on its way is given the wait to arrive. With the
            // budget spent there is no wait, and the log is read at once.
            backoff.wait(Some(&status)).await;
            match self.found_since(start, updates, backoff).await {
                Ok(Found::Applied(operation)) => {
                    return Ok(Updated {
                        operation: Some(*operation),
                        epoch: start.epoch,
                    });
                }
                Ok(Found::Moved(refs)) => {
                    // The store's own refusal says where the refs are now.
                    return Err(match SyncError::from_status(&status, self.scrub()) {
                        moved @ SyncError::RefMoved { .. } => moved,
                        _ => SyncError::RefMoved {
                            moved: refs.join(", "),
                        },
                    });
                }
                Ok(Found::Nothing) => {}
                Err(error) => return Err(unknown(error)),
            }
            if !retryable(&status) || backoff.spent() {
                return Err(unknown(SyncError::from_status(&status, self.scrub())));
            }
        }
    }

    /// Checks the answer a store gave to an `UpdateRefs`.
    fn updated(
        &self,
        updates: &[RefUpdate],
        sent: Option<Position>,
        answer: v1::UpdateRefsResponse,
    ) -> Result<Updated, SyncError> {
        let got = Position {
            epoch: answer.epoch,
            sequence: answer.head_sequence,
        };
        Position::check(sent, got)?;
        if let Some(operation) = &answer.operation {
            check_operation(operation, self.id())?;
            if !matches!(find(updates, vec![operation.clone()]), Found::Applied(_)) {
                return Err(SyncError::Protocol(
                    "UpdateRefs answered with another call's operation".to_owned(),
                ));
            }
        }
        if let Err(source) = self.positions.advance(got) {
            return Err(SyncError::UnsavedUpdate {
                operation: answer.operation.map(Box::new),
                source,
            });
        }
        Ok(Updated {
            operation: answer.operation,
            epoch: got.epoch,
        })
    }

    /// The answer to a resend that the store answered with no operation:
    /// everything holds. An earlier request can have landed after the log was
    /// read, so it is read once more for the operation that did it.
    async fn done_by(
        &self,
        start: Position,
        updates: &[RefUpdate],
        backoff: &mut Backoff,
    ) -> Result<Updated, SyncError> {
        let operation = match self.operations_after(start.sequence, backoff, within).await {
            Ok(listed) => match find(updates, listed.operations) {
                Found::Applied(operation) => Some(*operation),
                Found::Moved(_) | Found::Nothing => None,
            },
            Err(error @ (SyncError::StoreRestored { .. } | SyncError::StoreRolledBack { .. })) => {
                return Err(error);
            }
            Err(_) => None,
        };
        Ok(Updated {
            operation,
            epoch: start.epoch,
        })
    }

    /// What the log after `start` says about the call. Short of the head the
    /// repository had before it was read, it says only [`Found::Applied`]:
    /// this call's operation can be in the part not read.
    async fn found_since(
        &self,
        start: Position,
        updates: &[RefUpdate],
        backoff: &mut Backoff,
    ) -> Result<Found, SyncError> {
        // Asked first: everything recorded before this answer must then be in
        // the log, so a log that reaches this head has all of it.
        let now = self.fetch_info(backoff).await?.position;
        Position::check(Some(start), now)?;
        let (found, read) = loop {
            let listed = self
                .operations_after(start.sequence, backoff, within)
                .await?;
            let complete = listed
                .position
                .is_some_and(|read| read.sequence >= now.sequence);
            let found = find(updates, listed.operations);
            if complete || matches!(found, Found::Applied(_)) {
                break (found, listed.position);
            }
            if !backoff.wait(None).await {
                return Err(SyncError::NoProgress(
                    "the operation log does not reach the repository's head".to_owned(),
                ));
            }
        };
        // Saved once the log has been judged, so that a failure to save does
        // not hide what it showed.
        let mut shown = [Some(now), read].into_iter().flatten();
        match (shown.try_for_each(|at| self.positions.advance(at)), found) {
            (Ok(()), found) => Ok(found),
            (Err(source), Found::Applied(operation)) => Err(SyncError::UnsavedUpdate {
                operation: Some(operation),
                source,
            }),
            (Err(source), _) => Err(SyncError::Positions(source)),
        }
    }
}
