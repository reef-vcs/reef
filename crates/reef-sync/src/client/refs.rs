//! `ListRefs` and `UpdateRefs` (ADR 0127 decisions 9 and 12).

use std::collections::{BTreeMap, BTreeSet, HashSet};

use reef_api::store::v1;
use reef_api::store::v1::ref_service_client::RefServiceClient;
use reef_objects::ObjectId;
use reef_store_core::names::{RefKey, parse_object_id};
use reef_store_core::refs::validate_update_refs;
use tonic::{Code, Status};

use crate::client::Repository;
use crate::error::SyncError;
use crate::position::Position;
use crate::retry::{Backoff, retryable, unanchored_limit};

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
    /// The store operation that applied the updates; `None` when nothing
    /// needed changing.
    ///
    /// The operation can have been found in the log after the answer was
    /// lost. A later operation can then have moved a ref again, and another
    /// writer's identical update is indistinguishable from this one.
    pub operation: Option<v1::StoreOperation>,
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

/// Judges the operations recorded since a call was first sent.
///
/// An operation applied the call when everything it changed is one of the
/// call's updates and every update that moves a ref is among its changes. An
/// update that moves nothing may be absent: a store need not record it.
fn find(updates: &[RefUpdate], operations: Vec<v1::StoreOperation>) -> Found {
    let by_key: BTreeMap<&RefKey, &RefUpdate> =
        updates.iter().map(|update| (&update.key, update)).collect();
    let moving = updates
        .iter()
        .filter(|update| update.expected != update.new)
        .count();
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
                    } else if update.expected != update.new {
                        moved.insert(&update.key);
                    }
                }
                None => ours = false,
            }
        }
        if ours && moved.len() == moving {
            return Found::Applied(Box::new(operation));
        }
    }
    if touched.is_empty() {
        Found::Nothing
    } else {
        Found::Moved(touched.into_iter().collect())
    }
}

/// Whether `status` says the request was not applied.
fn refused(status: &Status) -> bool {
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
    /// When a request gets no usable answer, the store's log is read from
    /// where it was before the first one. If an operation there applied
    /// these updates, that is the answer, even if a later operation moved a
    /// ref again; if another operation moved one of these refs, the answer is
    /// [`SyncError::RefMoved`] and nothing is sent again; and only when no
    /// operation names them is the request sent again. A log that cannot be
    /// read is [`SyncError::OutcomeUnknown`].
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
            let sent = self.saved()?;
            let answer = self
                .connection()
                .attempt(request.clone(), |channel, request| async move {
                    RefServiceClient::new(channel).update_refs(request).await
                })
                .await;
            let status = match answer {
                Ok(answer) => return self.updated(updates, sent, answer),
                Err(status) => status,
            };
            if backoff.is_none() && refused(&status) {
                return Err(SyncError::from_status(&status, self.scrub()));
            }
            let backoff = backoff.get_or_insert_with(Backoff::new);
            // The log is read even with the budget spent: waiting first gives
            // a request still on its way the time to arrive.
            backoff.wait(Some(&status)).await;
            match self.found_since(start, updates, backoff).await? {
                Found::Applied(operation) => {
                    return Ok(Updated {
                        operation: Some(*operation),
                    });
                }
                Found::Moved(refs) if !refused(&status) => {
                    return Err(SyncError::RefMoved {
                        moved: refs.join(", "),
                    });
                }
                Found::Moved(_) | Found::Nothing => {}
            }
            if !retryable(&status) || backoff.spent() {
                return Err(SyncError::from_status(&status, self.scrub()));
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
        self.accept(
            sent,
            Position {
                epoch: answer.epoch,
                sequence: answer.head_sequence,
            },
        )?;
        if let Some(operation) = &answer.operation {
            let recorded = matches!(find(updates, vec![operation.clone()]), Found::Applied(_));
            if !recorded || operation.repository_id != self.id() {
                return Err(SyncError::Protocol(
                    "UpdateRefs answered with another call's operation".to_owned(),
                ));
            }
        }
        Ok(Updated {
            operation: answer.operation,
        })
    }

    /// Reads the log after `start`. An epoch or a position behind `start` is
    /// its own error; any other failure leaves the outcome unknown.
    async fn found_since(
        &self,
        start: Position,
        updates: &[RefUpdate],
        backoff: &mut Backoff,
    ) -> Result<Found, SyncError> {
        let read = async {
            let operations = self
                .operations_after(start.sequence, backoff, |backoff| {
                    if backoff.spent() {
                        Err(SyncError::NoProgress(
                            "the operation log did not end in time".to_owned(),
                        ))
                    } else {
                        Ok(())
                    }
                })
                .await?;
            // The log carries no epoch, so the repository is asked after it.
            let now = self.info_within(backoff).await?.position;
            Position::check(Some(start), now)?;
            Ok(find(updates, operations))
        };
        read.await.map_err(|error| match error {
            SyncError::StoreRestored { .. } | SyncError::StoreRolledBack { .. } => error,
            cause => SyncError::OutcomeUnknown {
                cause: Box::new(cause),
            },
        })
    }
}
