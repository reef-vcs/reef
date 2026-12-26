//! The store log over `reef.store.v1` (ADR 0127 decisions 10 and 13).

use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use prost::Message as _;
use reef_api::store::v1;
use tokio::time::MissedTickBehavior;
use tonic::Status;
use tonic::codegen::BoxStream;
use tonic::codegen::tokio_stream::Stream;

use crate::memory::refs::invalid_page_token;
use crate::memory::{
    MAX_BEHIND, Shared, conflict, failure, fingerprint, invalid_argument, make_token, now_ms,
    page_size, parse_token, resolved_repo,
};

/// The most operations one subscription frame carries.
const FRAME_OPERATIONS: usize = 1000;
/// The most operation bytes one subscription frame carries, 1 MiB.
const FRAME_BYTES: usize = 1 << 20;

/// `ListStoreOperations` (ADR 0127 decision 10).
pub(crate) fn list_store_operations(
    shared: &Shared,
    request: v1::ListStoreOperationsRequest,
) -> Result<v1::ListStoreOperationsResponse, Status> {
    let limit = page_size(request.page_size)?;
    let data = shared.lock();
    let repo_id = resolved_repo(&data, &request.repository)?;
    let repo = &data.repos[&repo_id];
    let parts: Vec<Vec<u8>> = vec![
        b"list_store_operations".to_vec(),
        repo_id.as_bytes().to_vec(),
        request.after_sequence.to_be_bytes().to_vec(),
    ];
    let fp = {
        let refs: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
        fingerprint(&refs)
    };
    let filtered: Vec<&v1::StoreOperation> = repo
        .operations
        .iter()
        .filter(|op| op.sequence > request.after_sequence)
        .collect();
    let offset = if request.page_token.is_empty() {
        0
    } else {
        parse_token(&request.page_token, fp, filtered.len()).ok_or_else(invalid_page_token)?
    };
    let start = offset.min(filtered.len());
    let end = (start + limit).min(filtered.len());
    let operations = filtered[start..end]
        .iter()
        .map(|op| (*op).clone())
        .collect();
    let next_page_token = if end < filtered.len() {
        make_token(fp, end)
    } else {
        String::new()
    };
    Ok(v1::ListStoreOperationsResponse {
        operations,
        next_page_token,
    })
}

fn op_matches(op: &v1::StoreOperation, change_ids: &[String], bookmarks: &[String]) -> bool {
    if change_ids.is_empty() && bookmarks.is_empty() {
        return true;
    }
    op.ref_changes.iter().any(|change| {
        change
            .r#ref
            .as_ref()
            .is_some_and(|name| match name.name.as_ref() {
                Some(v1::r#ref::Name::Bookmark(bookmark)) => bookmarks.contains(bookmark),
                Some(v1::r#ref::Name::ChangeId(change_id)) => change_ids.contains(change_id),
                None => false,
            })
    })
}

fn op_weight(op: &v1::StoreOperation) -> usize {
    op.encoded_len()
}

/// Decrements the open subscription count when its stream ends.
struct SubscriptionGuard {
    shared: Arc<Shared>,
}

impl Drop for SubscriptionGuard {
    fn drop(&mut self) {
        self.shared
            .subscriptions
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// A stream over an mpsc channel: pull-based backpressure with no extra
/// dependency.
struct ChannelStream<T> {
    rx: tokio::sync::mpsc::Receiver<Result<T, Status>>,
    _guard: SubscriptionGuard,
}

impl<T> Stream for ChannelStream<T> {
    type Item = Result<T, Status>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

/// The `STORE_RESTORED` refusal when the store's epoch has changed since the
/// subscription started.
fn restored_status(shared: &Shared, subscribed_epoch: u64) -> Option<Status> {
    let epoch = shared.lock().epoch;
    (epoch != subscribed_epoch).then(|| {
        conflict(
            reef_api::error::STORE_RESTORED,
            format!("the store is at epoch {epoch}, not {subscribed_epoch}"),
            BTreeMap::from([("epoch".to_owned(), epoch.to_string())]),
        )
    })
}

/// Builds the live frames for newly appended operations, or `None` when
/// the repository no longer exists.
fn drain_live(
    shared: &Shared,
    repo_id: &str,
    subscribed_epoch: u64,
    cursor: &mut u64,
    last_attestation: &mut u64,
    change_ids: &[String],
    bookmarks: &[String],
) -> Option<Result<Vec<v1::SubscribeStoreOperationsResponse>, Status>> {
    let data = shared.lock();
    if data.epoch != subscribed_epoch {
        return Some(Err(conflict(
            reef_api::error::STORE_RESTORED,
            format!(
                "the store is at epoch {}, not {subscribed_epoch}",
                data.epoch
            ),
            BTreeMap::from([("epoch".to_owned(), data.epoch.to_string())]),
        )));
    }
    let repo = data.repos.get(repo_id)?;
    let head = repo.head_sequence;
    if head.saturating_sub(*cursor) > MAX_BEHIND {
        return Some(Err(conflict(
            reef_api::error::TOO_FAR_BEHIND,
            format!(
                "the subscription is {} operations behind; at most {MAX_BEHIND}",
                head - *cursor
            ),
            BTreeMap::from([("head_sequence".to_owned(), head.to_string())]),
        )));
    }
    let mut out = Vec::new();
    loop {
        let mut operations = Vec::new();
        let mut weight = 0usize;
        let mut last = *cursor;
        for op in repo.operations.iter().filter(|op| op.sequence > *cursor) {
            let size = op_weight(op);
            if !operations.is_empty()
                && (operations.len() >= FRAME_OPERATIONS || weight + size > FRAME_BYTES)
            {
                break;
            }
            if op_matches(op, change_ids, bookmarks) {
                operations.push(op.clone());
                weight += size;
            }
            last = op.sequence;
        }
        let attestation = repo.attestation_sequence;
        if last == *cursor {
            if attestation != *last_attestation {
                *last_attestation = attestation;
                out.push(v1::SubscribeStoreOperationsResponse {
                    operations: Vec::new(),
                    head_sequence: *cursor,
                    attestation_sequence: attestation,
                    live: true,
                    epoch: data.epoch,
                });
            }
            break;
        }
        *cursor = last;
        *last_attestation = attestation;
        if !operations.is_empty() {
            out.push(v1::SubscribeStoreOperationsResponse {
                operations,
                head_sequence: *cursor,
                attestation_sequence: attestation,
                live: true,
                epoch: data.epoch,
            });
        }
    }
    Some(Ok(out))
}

/// The empty keepalive frame for the current cursor.
fn keepalive_frame(
    shared: &Shared,
    repo_id: &str,
    cursor: u64,
) -> Option<v1::SubscribeStoreOperationsResponse> {
    let data = shared.lock();
    let repo = data.repos.get(repo_id)?;
    Some(v1::SubscribeStoreOperationsResponse {
        operations: Vec::new(),
        head_sequence: cursor,
        attestation_sequence: repo.attestation_sequence,
        live: true,
        epoch: data.epoch,
    })
}

/// `SubscribeStoreOperations` (ADR 0127 decision 13).
pub(crate) fn subscribe_store_operations(
    shared: Arc<Shared>,
    request: v1::SubscribeStoreOperationsRequest,
) -> Result<BoxStream<v1::SubscribeStoreOperationsResponse>, Status> {
    let data = shared.lock();
    let repo_id = resolved_repo(&data, &request.repository)?;
    if request.epoch.is_some() && request.after_sequence.is_none() {
        return Err(invalid_argument(
            "",
            "epoch is set without after_sequence",
            BTreeMap::new(),
        ));
    }
    if let Some(epoch) = request.epoch
        && epoch != data.epoch
    {
        return Err(conflict(
            reef_api::error::STORE_RESTORED,
            format!("the store is at epoch {}, not {epoch}", data.epoch),
            BTreeMap::from([("epoch".to_owned(), data.epoch.to_string())]),
        ));
    }
    let repo = &data.repos[&repo_id];
    let head = repo.head_sequence;
    let after = request.after_sequence.unwrap_or(head);
    let cursor_start = after.min(head);
    if head > after && head - after > MAX_BEHIND {
        return Err(conflict(
            reef_api::error::TOO_FAR_BEHIND,
            format!(
                "the subscription is {} operations behind; at most {MAX_BEHIND}",
                head - after
            ),
            BTreeMap::from([("head_sequence".to_owned(), head.to_string())]),
        ));
    }
    let previous = shared
        .subscriptions
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if previous >= shared.subscription_limit {
        shared
            .subscriptions
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        return Err(failure(
            tonic::Code::Unavailable,
            reef_api::v1::ErrorKind::Unavailable,
            reef_api::error::TOO_MANY_SUBSCRIPTIONS,
            "the store holds its limit of subscriptions",
            BTreeMap::from([("limit".to_owned(), shared.subscription_limit.to_string())]),
        ));
    }
    let guard = SubscriptionGuard {
        shared: Arc::clone(&shared),
    };
    let subscribed_epoch = data.epoch;
    let start_ms = now_ms(data.clock_offset);
    let mut version = shared.version.subscribe();
    let _ = version.borrow_and_update();
    let mut keepalive = shared.keepalive.subscribe();
    let _ = keepalive.borrow_and_update();
    let mut clock = shared.clock.subscribe();
    let _ = clock.borrow_and_update();
    let mut shutdown = shared.shutdown.subscribe();
    let _ = shutdown.borrow_and_update();
    let mut frames: Vec<v1::SubscribeStoreOperationsResponse> = Vec::new();
    let mut cursor = cursor_start;
    let mut last_attestation = repo.attestation_sequence;
    let change_ids = request.change_ids;
    let bookmarks = request.bookmarks;
    // Replay everything after the cursor, in frames of at most 1,000
    // operations and 1 MiB.
    loop {
        let repo = &data.repos[&repo_id];
        let mut operations = Vec::new();
        let mut weight = 0usize;
        let mut last = cursor;
        for op in repo.operations.iter().filter(|op| op.sequence > cursor) {
            let size = op_weight(op);
            if !operations.is_empty()
                && (operations.len() >= FRAME_OPERATIONS || weight + size > FRAME_BYTES)
            {
                break;
            }
            if op_matches(op, &change_ids, &bookmarks) {
                operations.push(op.clone());
                weight += size;
            }
            last = op.sequence;
        }
        if last == cursor {
            break;
        }
        cursor = last;
        last_attestation = repo.attestation_sequence;
        if !operations.is_empty() {
            frames.push(v1::SubscribeStoreOperationsResponse {
                operations,
                head_sequence: cursor,
                attestation_sequence: repo.attestation_sequence,
                live: false,
                epoch: data.epoch,
            });
        }
    }
    drop(data);

    let (tx, rx) =
        tokio::sync::mpsc::channel::<Result<v1::SubscribeStoreOperationsResponse, Status>>(8);
    let keepalive_ms = i64::try_from(crate::memory::KEEPALIVE.as_millis()).unwrap_or(i64::MAX);
    tokio::spawn(async move {
        if *shutdown.borrow() {
            return;
        }
        let mut last_keepalive_ms = start_ms;
        for frame in frames {
            if tx.send(Ok(frame)).await.is_err() {
                return;
            }
            last_keepalive_ms = shared.now_ms();
        }
        let mut ticker = tokio::time::interval_at(
            tokio::time::Instant::now() + crate::memory::KEEPALIVE,
            crate::memory::KEEPALIVE,
        );
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    let now = shared.now_ms();
                    if now.saturating_sub(last_keepalive_ms) < keepalive_ms {
                        continue;
                    }
                    if let Some(status) = restored_status(&shared, subscribed_epoch) {
                        let _ = tx.send(Err(status)).await;
                        return;
                    }
                    let Some(frame) = keepalive_frame(&shared, &repo_id, cursor) else {
                        return;
                    };
                    if tx.send(Ok(frame)).await.is_err() {
                        return;
                    }
                    last_keepalive_ms = now;
                }
                changed = version.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    let Some(result) = drain_live(
                        &shared,
                        &repo_id,
                        subscribed_epoch,
                        &mut cursor,
                        &mut last_attestation,
                        &change_ids,
                        &bookmarks,
                    ) else {
                        return;
                    };
                    match result {
                        Ok(out) => {
                            // A bump from another repository, an upload or a
                            // filtered-out ref move produces no frame for this
                            // subscriber and must not reset its keepalive.
                            let sent = !out.is_empty();
                            for frame in out {
                                if tx.send(Ok(frame)).await.is_err() {
                                    return;
                                }
                            }
                            if sent {
                                last_keepalive_ms = shared.now_ms();
                            }
                        }
                        Err(status) => {
                            let _ = tx.send(Err(status)).await;
                            return;
                        }
                    }
                }
                changed = keepalive.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    if let Some(status) = restored_status(&shared, subscribed_epoch) {
                        let _ = tx.send(Err(status)).await;
                        return;
                    }
                    let Some(frame) = keepalive_frame(&shared, &repo_id, cursor) else {
                        return;
                    };
                    if tx.send(Ok(frame)).await.is_err() {
                        return;
                    }
                    last_keepalive_ms = shared.now_ms();
                }
                changed = clock.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    let now = shared.now_ms();
                    if now.saturating_sub(last_keepalive_ms) < keepalive_ms {
                        continue;
                    }
                    if let Some(status) = restored_status(&shared, subscribed_epoch) {
                        let _ = tx.send(Err(status)).await;
                        return;
                    }
                    let Some(frame) = keepalive_frame(&shared, &repo_id, cursor) else {
                        return;
                    };
                    if tx.send(Ok(frame)).await.is_err() {
                        return;
                    }
                    last_keepalive_ms = now;
                }
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        return;
                    }
                }
                () = tx.closed() => {
                    return;
                }
            }
        }
    });
    Ok(Box::pin(ChannelStream { rx, _guard: guard }))
}
