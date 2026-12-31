//! The store log over `reef.store.v1` (ADR 0127 decisions 10 and 13),
//! driving `reef-store-core`'s subscription checks and `LogFramer`.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use reef_api::store::v1;
use reef_store_core::errors::repository_not_found;
use reef_store_core::errors::{Bound, invalid_page_token, too_many_subscriptions};
use reef_store_core::limits::{KEEPALIVE_MS, MAX_BATCH_BYTES};
use reef_store_core::log::{LogFramer, Start, check_live, op_weight, subscribe_start};
use reef_store_core::tokens::{Cursor, fingerprint, make, page_size, parse};
use tokio::time::MissedTickBehavior;
use tonic::Status;
use tonic::codegen::BoxStream;
use tonic::codegen::tokio_stream::Stream;

use crate::memory::Shared;
use crate::memory::access::Granted;

/// `ListStoreOperations` (ADR 0127 decision 10), paged by keyset cursor and
/// cut by the operations' encoded bytes, as a message has a size limit.
pub(crate) fn list_store_operations(
    shared: &Shared,
    granted: &Granted,
    request: v1::ListStoreOperationsRequest,
) -> Result<v1::ListStoreOperationsResponse, Status> {
    let limit = page_size(request.page_size)?;
    let data = shared.lock();
    let repo_id = granted.id();
    let Some(repo) = data.repos.get(repo_id) else {
        return Err(repository_not_found(&request.repository));
    };
    let parts: Vec<Vec<u8>> = vec![
        b"list_store_operations".to_vec(),
        repo_id.as_bytes().to_vec(),
        request.after_sequence.to_be_bytes().to_vec(),
    ];
    let fp = {
        let refs: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
        fingerprint(&refs)
    };
    let cursor = if request.page_token.is_empty() {
        None
    } else {
        match parse(&request.page_token, fp) {
            Some(Cursor::AfterSequence(sequence)) => Some(sequence),
            _ => return Err(invalid_page_token()),
        }
    };
    let floor = cursor.map_or(request.after_sequence, |after| {
        after.max(request.after_sequence)
    });
    let mut filtered = repo
        .operations
        .iter()
        .filter(|op| op.sequence > floor)
        .peekable();
    let mut operations = Vec::new();
    let mut bytes = 0;
    while operations.len() < limit {
        let Some(op) = filtered.peek() else { break };
        bytes += op_weight(op);
        if !operations.is_empty() && bytes > MAX_BATCH_BYTES {
            break;
        }
        operations.extend(filtered.next().cloned());
    }
    // A page that names a next one reaches no further than its last
    // operation; the last page reaches the repository's head.
    let (next_page_token, head_sequence) = match operations.last() {
        Some(last) if filtered.peek().is_some() => (
            make(fp, &Cursor::AfterSequence(last.sequence)),
            last.sequence,
        ),
        _ => (String::new(), repo.head_sequence),
    };
    Ok(v1::ListStoreOperationsResponse {
        operations,
        next_page_token,
        head_sequence,
        epoch: data.epoch,
    })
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
    let data = shared.lock();
    check_live(subscribed_epoch, data.epoch, 0, 0).err()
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
    if let Err(status) = check_live(subscribed_epoch, data.epoch, *cursor, *cursor) {
        return Some(Err(status));
    }
    let repo = data.repos.get(repo_id)?;
    let head = repo.head_sequence;
    if let Err(status) = check_live(subscribed_epoch, data.epoch, head, *cursor) {
        return Some(Err(status));
    }
    let attestation = repo.attestation_sequence;
    let mut out = Vec::new();
    let mut packer = LogFramer::new(change_ids.to_vec(), bookmarks.to_vec(), true);
    packer.set_meta(attestation, data.epoch);
    let start_cursor = *cursor;
    for op in repo
        .operations
        .iter()
        .filter(move |op| op.sequence > start_cursor)
    {
        if let Some(frame) = packer.push(Arc::new(op.clone())) {
            out.push(frame);
        }
        *cursor = op.sequence;
    }
    if let Some(frame) = packer.flush(*cursor, attestation, data.epoch) {
        out.push(frame);
    }
    if *cursor == start_cursor {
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
    } else {
        *last_attestation = attestation;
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
    granted: &Granted,
    request: v1::SubscribeStoreOperationsRequest,
) -> Result<BoxStream<v1::SubscribeStoreOperationsResponse>, Status> {
    let data = shared.lock();
    let repo_id = granted.id().to_owned();
    let Some(repo) = data.repos.get(&repo_id) else {
        return Err(repository_not_found(&request.repository));
    };
    let head = repo.head_sequence;
    let Start {
        cursor: cursor_start,
        epoch: _,
    } = subscribe_start(&request, data.epoch, head)?;
    let previous = shared
        .subscriptions
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if previous >= shared.subscription_limit {
        shared
            .subscriptions
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        return Err(too_many_subscriptions(
            shared.subscription_limit,
            Bound::Replica,
        ));
    }
    let guard = SubscriptionGuard {
        shared: Arc::clone(&shared),
    };
    let subscribed_epoch = data.epoch;
    let start_ms = crate::memory::objects::now_ms(data.clock_offset);
    let mut version = shared.version.subscribe();
    let _ = version.borrow_and_update();
    let mut keepalive = shared.keepalive.subscribe();
    let _ = keepalive.borrow_and_update();
    let mut clock = shared.clock.subscribe();
    let _ = clock.borrow_and_update();
    let mut shutdown = shared.shutdown.subscribe();
    let _ = shutdown.borrow_and_update();
    let change_ids = request.change_ids;
    let bookmarks = request.bookmarks;
    let mut frames: Vec<v1::SubscribeStoreOperationsResponse> = Vec::new();
    let mut cursor = cursor_start;
    let attestation_sequence = repo.attestation_sequence;
    let mut packer = LogFramer::new(change_ids.clone(), bookmarks.clone(), false);
    packer.set_meta(attestation_sequence, data.epoch);
    for op in repo
        .operations
        .iter()
        .filter(|op| op.sequence > cursor_start)
    {
        if let Some(frame) = packer.push(Arc::new(op.clone())) {
            frames.push(frame);
        }
        cursor = op.sequence;
    }
    if let Some(frame) = packer.flush(cursor, attestation_sequence, data.epoch) {
        frames.push(frame);
    }
    let mut last_attestation = attestation_sequence;
    drop(data);

    let (tx, rx) =
        tokio::sync::mpsc::channel::<Result<v1::SubscribeStoreOperationsResponse, Status>>(8);
    let keepalive_ms = KEEPALIVE_MS;
    let keepalive_every = Duration::from_millis(u64::try_from(KEEPALIVE_MS).unwrap_or(15_000));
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
            tokio::time::Instant::now() + keepalive_every,
            keepalive_every,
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
