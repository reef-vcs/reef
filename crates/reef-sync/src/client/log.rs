//! `ListStoreOperations` and `SubscribeStoreOperations` (ADR 0127 decisions
//! 10 and 13).

use std::time::Duration;

use reef_api::store::v1;
use reef_api::store::v1::log_service_client::LogServiceClient;
use reef_store_core::limits::FRAME_OPERATIONS;
use reef_store_core::names::{RefKey, is_lower_hex};
use tonic::{Status, Streaming};

use crate::client::Repository;
use crate::error::SyncError;
use crate::position::Position;
use crate::retry::Backoff;

/// The most operations one listing returns.
const MAX_LISTED_OPERATIONS: usize = 100_000;
/// How long a subscription may be silent. A store sends a keepalive every
/// 15 s.
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// One frame of a subscription.
#[derive(Clone, Debug, PartialEq)]
pub struct Frame {
    /// The operations, in sequence order.
    pub operations: Vec<v1::StoreOperation>,
    /// Everything up to here was sent or filtered out.
    pub head_sequence: u64,
    /// The repository's newest attestation sequence.
    pub attestation_sequence: u64,
    /// Whether the frame was sent live rather than replayed.
    pub live: bool,
}

/// An open `SubscribeStoreOperations` stream. It ends on the first error;
/// subscribing again is the caller's job, since a store holds a bounded
/// number of them.
#[derive(Debug)]
pub struct Subscription {
    repository: Repository,
    stream: Streaming<v1::SubscribeStoreOperationsResponse>,
    /// The position saved when the subscription was asked for, then the
    /// epoch of its first frame.
    sent: Option<Position>,
    /// The `head_sequence` no later frame may be behind.
    head: u64,
    /// The sequence of the last operation received.
    last: u64,
}

fn check_operation(operation: &v1::StoreOperation, repository: &str) -> Result<(), SyncError> {
    let commit = |id: &str| id.is_empty() || is_lower_hex(id, 64);
    let changes = operation.ref_changes.iter().all(|change| {
        change.r#ref.as_ref().and_then(RefKey::from_wire).is_some()
            && commit(&change.old_commit_id)
            && commit(&change.new_commit_id)
    });
    if operation.repository_id != repository || !changes {
        return Err(SyncError::Protocol(format!(
            "operation {} is not one of this repository's",
            operation.sequence
        )));
    }
    Ok(())
}

impl Repository {
    /// Every operation after `after_sequence`, in order.
    pub async fn list_store_operations(
        &self,
        after_sequence: u64,
    ) -> Result<Vec<v1::StoreOperation>, SyncError> {
        self.operations_after(after_sequence, &mut Backoff::new(), |backoff| {
            backoff.progressed();
            Ok(())
        })
        .await
    }

    /// Pages the log after `after_sequence`. `between` runs after each page
    /// that names a next one, and ends the listing by failing.
    pub(super) async fn operations_after(
        &self,
        after_sequence: u64,
        backoff: &mut Backoff,
        between: impl Fn(&mut Backoff) -> Result<(), SyncError>,
    ) -> Result<Vec<v1::StoreOperation>, SyncError> {
        let mut request = v1::ListStoreOperationsRequest {
            repository: self.id().to_owned(),
            after_sequence,
            page_size: 1000,
            page_token: String::new(),
        };
        let mut operations: Vec<v1::StoreOperation> = Vec::new();
        let mut last = after_sequence;
        loop {
            let ((), answer) = self
                .connection()
                .retried(
                    backoff,
                    request.clone(),
                    |channel, request| async move {
                        LogServiceClient::new(channel)
                            .list_store_operations(request)
                            .await
                    },
                    || Ok(()),
                )
                .await?;
            let empty = answer.operations.is_empty();
            for operation in answer.operations {
                check_operation(&operation, self.id())?;
                if operation.sequence <= last {
                    return Err(SyncError::Protocol(
                        "the operation log does not advance".to_owned(),
                    ));
                }
                last = operation.sequence;
                operations.push(operation);
            }
            if answer.next_page_token.is_empty() {
                return Ok(operations);
            }
            if empty || operations.len() >= MAX_LISTED_OPERATIONS {
                return Err(SyncError::Protocol(
                    "the operation log does not end".to_owned(),
                ));
            }
            between(backoff)?;
            request.page_token = answer.next_page_token;
        }
    }

    /// Follows the log from `after_sequence`, or from its head, for the
    /// bookmarks and change ids given; with both empty, for everything.
    pub async fn subscribe(
        &self,
        after_sequence: Option<u64>,
        bookmarks: &[String],
        change_ids: &[String],
    ) -> Result<Subscription, SyncError> {
        let sent = self.saved()?;
        let request = v1::SubscribeStoreOperationsRequest {
            repository: self.id().to_owned(),
            after_sequence,
            change_ids: change_ids.to_vec(),
            bookmarks: bookmarks.to_vec(),
            // A store takes an epoch only beside a cursor. Without one, the first
            // frame's epoch is checked against the saved one.
            epoch: after_sequence.and(sent.map(|position| position.epoch)),
        };
        let stream = self
            .connection()
            .attempt(request, |channel, request| async move {
                LogServiceClient::new(channel)
                    .subscribe_store_operations(request)
                    .await
            })
            .await
            .map_err(|status| SyncError::from_status(&status, self.scrub()))?;
        Ok(Subscription {
            repository: self.clone(),
            stream,
            sent,
            head: after_sequence.unwrap_or(0),
            last: after_sequence.unwrap_or(0),
        })
    }
}

impl Subscription {
    /// The next frame, checked; `None` when the store ends the stream.
    pub async fn next(&mut self) -> Result<Option<Frame>, SyncError> {
        let message = tokio::time::timeout(IDLE_TIMEOUT, self.stream.message())
            .await
            .unwrap_or_else(|_| Err(Status::deadline_exceeded("the subscription went silent")));
        let Some(frame) =
            message.map_err(|status| SyncError::from_status(&status, self.repository.scrub()))?
        else {
            return Ok(None);
        };
        let got = Position {
            epoch: frame.epoch,
            sequence: frame.head_sequence,
        };
        // A replayed frame is behind the head by design; a live one is not.
        let floor = match self.sent {
            Some(sent) if frame.live => sent.sequence.max(self.head),
            _ => self.head,
        };
        Position::check(
            Some(Position {
                epoch: self.sent.map_or(got.epoch, |sent| sent.epoch),
                sequence: floor,
            }),
            got,
        )?;
        if frame.operations.len() > FRAME_OPERATIONS {
            return Err(SyncError::Protocol(
                "a frame carries too many operations".to_owned(),
            ));
        }
        for operation in &frame.operations {
            check_operation(operation, self.repository.id())?;
            if operation.sequence <= self.last || operation.sequence > frame.head_sequence {
                return Err(SyncError::Protocol(
                    "a frame's operations are out of order".to_owned(),
                ));
            }
            self.last = operation.sequence;
        }
        self.head = frame.head_sequence;
        self.sent.get_or_insert(Position {
            epoch: got.epoch,
            sequence: 0,
        });
        self.repository
            .positions
            .advance(got)
            .map_err(SyncError::Positions)?;
        Ok(Some(Frame {
            operations: frame.operations,
            head_sequence: frame.head_sequence,
            attestation_sequence: frame.attestation_sequence,
            live: frame.live,
        }))
    }
}
