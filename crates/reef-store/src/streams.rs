//! What a fetch stream may hold and what ends it (ADR 0129 decisions 9 and
//! 13).
//!
//! A stream's frames are made by a task of its own, one at a time, and taken
//! by its response's body. Its places, 16 a token and 64 a repository, are
//! held by both, so a client that hangs up gets one back only once the work
//! for it has stopped. It ends when its token ends, when the tokens are too
//! old to judge by, when the server stops, and when its reader takes no frame
//! for a minute.
//!
//! hyper does not poll the body of a reader that has closed its window, so
//! nothing can be said to such a reader, and its body and places stay. Its
//! connection is closed when an ending is not taken.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use reef_api::store::auth::{AuthError, Authorizer, Caller, Resource};
use reef_api::v1::Access;
use reef_store_core::errors::{exhausted, unavailable, unavailable_cause};
use reef_store_core::names::RepoId;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::time::{interval, timeout};
use tokio_util::sync::CancellationToken;
use tonic::Status;
use tonic::codegen::BoxStream;
use tonic::codegen::tokio_stream::Stream;

use crate::limits::{Peer, Permit, Slots};
use crate::metrics::StoreMetrics;
use crate::service::Age;
use crate::store::{RETRY_AFTER_MS, system_time};

const PER_TOKEN: usize = 16;
const PER_REPOSITORY: usize = 64;
/// What a stream is counted as holding beside its plan and a large object:
/// the frames on their way, and what reading and encoding them takes.
const STREAM_BYTES: usize = 4 << 20;
/// What the replica's streams may hold between them: 64 of them, and 64 MiB
/// of plans. One token may hold half.
pub(crate) const MEMORY: usize = 320 << 20;
/// How many wide plans run at once; the next one waits. Each churns through
/// buffers that the allocator may keep after they are freed.
const WIDE_PLANS: usize = 2;
/// What the replica's plans may have in hand of trees and chunk lists at once,
/// read and being decoded. A round waits for its part of it.
const DECODING: usize = 128 << 20;
/// What a byte of a tree takes while it is read and decoded: the bytes twice,
/// its entries twice, and the walk's place for each.
const DECODED: usize = 8;
/// How long a reader may leave a frame.
pub(crate) const STALL: Duration = Duration::from_secs(60);
/// How long an ending may wait to be taken before the connection is closed.
pub(crate) const GRACE: Duration = Duration::from_secs(5);
/// The most tree entries one walk looks at: many times what a repository of a
/// million objects holds, and a few seconds of one core.
pub(crate) const WALK_WORK: u64 = 1 << 26;
/// Between two looks at whether a stream may go on.
const JUDGE_EVERY: Duration = Duration::from_secs(1);

/// The bytes the streams hold, in all and by token.
struct Budget {
    most: usize,
    held: Mutex<(usize, HashMap<String, usize>)>,
}

impl Budget {
    /// Counts `token` as holding `now` bytes where it held `before`; `false`,
    /// and nothing counted, when that is more than there is room for.
    fn change(&self, token: &str, before: usize, now: usize) -> bool {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        let (all, by_token) = &mut *held;
        let mine = by_token.get(token).copied().unwrap_or(0);
        let (all_after, mine_after) = (*all - before + now, mine - before + now);
        if now > before && (all_after > self.most || mine_after > self.most / 2) {
            return false;
        }
        *all = all_after;
        if mine_after == 0 {
            by_token.remove(token);
        } else {
            by_token.insert(token.to_owned(), mine_after);
        }
        true
    }
}

/// One stream: its places, and what it is counted as holding. Its task and its
/// body both hold it.
pub(crate) struct Entry {
    caller: Caller,
    repository: RepoId,
    budget: Arc<Budget>,
    bytes: AtomicUsize,
    metrics: StoreMetrics,
    _places: (Permit, Permit),
}

impl Entry {
    /// Counts the stream as holding `bytes` beside what every stream does, or
    /// refuses it. Only the stream's task counts.
    pub(crate) fn holds(&self, bytes: usize) -> Result<(), Status> {
        let now = STREAM_BYTES.saturating_add(bytes);
        let before = self.bytes.load(Ordering::Relaxed);
        if !self.budget.change(&self.caller.token_id, before, now) {
            self.metrics.refused("fetch_memory", self.repository);
            return Err(exhausted("fetch_memory", RETRY_AFTER_MS));
        }
        self.bytes.store(now, Ordering::Relaxed);
        Ok(())
    }

    pub(crate) fn repository(&self) -> RepoId {
        self.repository
    }
}

impl Drop for Entry {
    fn drop(&mut self) {
        let held = self.bytes.load(Ordering::Relaxed);
        self.budget.change(&self.caller.token_id, held, 0);
    }
}

/// Whether a stream may still go on.
pub(crate) struct Judge {
    /// `None` where the server was given an authenticator of its own.
    pub(crate) age: Option<Arc<Age>>,
    pub(crate) authorizer: Arc<dyn Authorizer>,
    /// Cancelled once a stopping server's grace is over.
    pub(crate) ended: CancellationToken,
}

impl Judge {
    fn judge(&self, caller: &Caller, repository: &str, method: &str) -> Result<(), Status> {
        if let Some(age) = &self.age {
            if age.tokens.older_than(age.clock.boot_now(), age.limit) {
                return Err(unavailable_cause("tokens_unread", RETRY_AFTER_MS));
            }
            let now = system_time(age.clock.now_ms());
            if let Some(state) = age.tokens.state_now(&caller.token_id, now) {
                return Err(AuthError::TokenInvalid { state }.status());
            }
        }
        self.authorizer
            .allow(
                caller,
                Resource::Repository(repository),
                Access::Read,
                method,
            )
            .map_err(|error| error.status())
    }

    /// Answers why the stream has to end, when it has to.
    async fn watch(&self, caller: &Caller, repository: RepoId, method: &str) -> Status {
        let repository = repository.to_string();
        let mut ticks = interval(JUDGE_EVERY);
        loop {
            tokio::select! {
                () = self.ended.cancelled() => return unavailable(RETRY_AFTER_MS),
                _ = ticks.tick() => {}
            }
            if let Err(status) = self.judge(caller, &repository, method) {
                return status;
            }
        }
    }
}

/// The fetch streams of one replica.
pub(crate) struct Streams {
    per_token: Arc<Slots>,
    per_repository: Arc<Slots>,
    budget: Arc<Budget>,
    /// The database reads streams have under way, so that they leave the
    /// other calls their part of the pool.
    pub(crate) reads: Arc<Semaphore>,
    decoding: Decoding,
    wide: Arc<Semaphore>,
    judge: Arc<Judge>,
    metrics: StoreMetrics,
    stall: Duration,
    grace: Duration,
    walk_work: u64,
}

/// The bounds a test shortens.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Bounds {
    pub(crate) memory: usize,
    pub(crate) stall: Duration,
    pub(crate) grace: Duration,
    pub(crate) walk_work: u64,
    pub(crate) reads: usize,
}

/// The replica's part for trees being decoded, in KiB.
#[derive(Clone)]
pub(crate) struct Decoding(Arc<Semaphore>);

impl Decoding {
    /// A part for `bytes` of encodings, once there is one; all of it for more
    /// than it holds.
    pub(crate) async fn part(&self, bytes: u64) -> Result<OwnedSemaphorePermit, Status> {
        let bytes = usize::try_from(bytes).unwrap_or(usize::MAX);
        let kib = (bytes.saturating_mul(DECODED).min(DECODING) >> 10).max(1);
        let kib = u32::try_from(kib).unwrap_or(u32::MAX);
        let part = self.0.clone().acquire_many_owned(kib).await;
        part.map_err(|_| unavailable(RETRY_AFTER_MS))
    }
}

/// A stream that was let open, before its task.
pub(crate) struct Opened {
    pub(crate) entry: Arc<Entry>,
    pub(crate) reads: Arc<Semaphore>,
    pub(crate) decoding: Decoding,
    /// The places of wide plans.
    pub(crate) wide: Arc<Semaphore>,
    /// The most tree entries its plan may look at.
    pub(crate) walk_work: u64,
    judge: Arc<Judge>,
    peer: Option<Peer>,
    method: &'static str,
    stall: Duration,
    grace: Duration,
}

impl Streams {
    pub(crate) fn new(judge: Judge, metrics: StoreMetrics, bounds: Bounds) -> Self {
        Self {
            per_token: Slots::new(PER_TOKEN),
            per_repository: Slots::new(PER_REPOSITORY),
            budget: Arc::new(Budget {
                most: bounds.memory,
                held: Mutex::default(),
            }),
            reads: Arc::new(Semaphore::new(bounds.reads.max(1))),
            decoding: Decoding(Arc::new(Semaphore::new(DECODING >> 10))),
            wide: Arc::new(Semaphore::new(WIDE_PLANS)),
            judge: Arc::new(judge),
            metrics,
            stall: bounds.stall,
            grace: bounds.grace,
            walk_work: bounds.walk_work,
        }
    }

    /// A place for one more stream of `caller` on `repository`, asked for on
    /// `peer`'s connection.
    pub(crate) fn open(
        &self,
        caller: Caller,
        repository: RepoId,
        method: &'static str,
        peer: Option<Peer>,
    ) -> Result<Opened, Status> {
        let place = |slots: &Arc<Slots>, key: &str, limit: &'static str| {
            slots.take(key).ok_or_else(|| {
                self.metrics.refused(limit, repository);
                exhausted(limit, RETRY_AFTER_MS)
            })
        };
        let places = (
            place(&self.per_token, &caller.token_id, "fetch_streams_per_token")?,
            place(
                &self.per_repository,
                &repository.to_string(),
                "fetch_streams_per_repository",
            )?,
        );
        let entry = Entry {
            caller,
            repository,
            budget: self.budget.clone(),
            bytes: AtomicUsize::new(0),
            metrics: self.metrics.clone(),
            _places: places,
        };
        entry.holds(0)?;
        Ok(Opened {
            entry: Arc::new(entry),
            reads: self.reads.clone(),
            decoding: self.decoding.clone(),
            wide: self.wide.clone(),
            walk_work: self.walk_work,
            judge: self.judge.clone(),
            peer,
            method,
            stall: self.stall,
            grace: self.grace,
        })
    }
}

/// What the task puts before the body.
enum Item<T> {
    Frame(T),
    /// Every frame was sent.
    Done,
    /// Wakes a body that waits; why the stream ends is beside the channel.
    Ended,
}

/// Where a stream's task puts its frames: one waits to be taken at most.
pub(crate) struct Outlet<T> {
    sender: mpsc::Sender<Item<T>>,
    stall: Duration,
}

fn stalled() -> Status {
    unavailable_cause("reader_stalled", RETRY_AFTER_MS)
}

/// A place in the channel, which is there once the reader took what was in it.
async fn place<T>(
    sender: &mpsc::Sender<Item<T>>,
    stall: Duration,
) -> Result<mpsc::Permit<'_, Item<T>>, Status> {
    match timeout(stall, sender.reserve()).await {
        Ok(Ok(place)) => Ok(place),
        // The body is gone, and this task is about to be dropped.
        Ok(Err(_)) => Err(unavailable(RETRY_AFTER_MS)),
        Err(_) => Err(stalled()),
    }
}

impl<T> Outlet<T> {
    /// Waits until the reader took the last frame, so that the next is not
    /// read before there is somewhere for it to go.
    pub(crate) async fn room(&self) -> Result<(), Status> {
        place(&self.sender, self.stall).await.map(drop)
    }

    pub(crate) async fn send(&self, frame: T) -> Result<(), Status> {
        place(&self.sender, self.stall)
            .await?
            .send(Item::Frame(frame));
        Ok(())
    }
}

impl Opened {
    /// Starts the task that makes the stream's frames with `work`, and answers
    /// the body that takes them.
    pub(crate) fn serve<T, W>(self, work: impl FnOnce(Outlet<T>) -> W) -> BoxStream<T>
    where
        T: Send + 'static,
        W: Future<Output = Result<(), Status>> + Send + 'static,
    {
        let Opened {
            entry,
            judge,
            peer,
            method,
            stall,
            grace,
            ..
        } = self;
        let (sender, receiver) = mpsc::channel(1);
        let ended = Arc::new(OnceLock::new());
        let body = Body {
            receiver: Some(receiver),
            ended: ended.clone(),
            _entry: entry.clone(),
        };
        let work = work(Outlet {
            sender: sender.clone(),
            stall,
        });
        tokio::spawn(async move {
            let finish = async {
                work.await?;
                place(&sender, stall).await?.send(Item::Done);
                // The body is dropped once the reader took that too.
                timeout(stall, sender.closed()).await.map_err(|_| stalled())
            };
            let status = tokio::select! {
                () = sender.closed() => return,
                status = judge.watch(&entry.caller, entry.repository, method) => status,
                finished = finish => match finished {
                    Ok(()) => return,
                    Err(status) => status,
                },
            };
            let _ = ended.set(status);
            let _ = sender.try_send(Item::Ended);
            if timeout(grace, sender.closed()).await.is_err()
                && let Some(peer) = peer
            {
                tracing::debug!(
                    repository_id = %entry.repository,
                    "closing a connection whose reader takes nothing"
                );
                peer.close();
            }
        });
        Box::pin(body)
    }
}

/// A response's body.
struct Body<T> {
    /// `None` once the stream has said how it ended.
    receiver: Option<mpsc::Receiver<Item<T>>>,
    ended: Arc<OnceLock<Status>>,
    _entry: Arc<Entry>,
}

impl<T> Stream for Body<T> {
    type Item = Result<T, Status>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let Some(receiver) = self.receiver.as_mut() else {
            return Poll::Ready(None);
        };
        let item = ready!(receiver.poll_recv(cx));
        let last = match (self.ended.get(), item) {
            (Some(status), _) => Some(Err(status.clone())),
            (None, Some(Item::Frame(frame))) => return Poll::Ready(Some(Ok(frame))),
            (None, Some(Item::Done)) => None,
            // The task is gone without saying how the stream ends.
            (None, Some(Item::Ended) | None) => Some(Err(unavailable(RETRY_AFTER_MS))),
        };
        self.receiver = None;
        Poll::Ready(last)
    }
}
