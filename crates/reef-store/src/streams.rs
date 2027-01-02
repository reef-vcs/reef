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
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use reef_api::store::auth::{AuthError, Authorizer, Caller, Resource};
use reef_api::v1::Access;
use reef_store_core::errors::{beyond, exhausted, unavailable, unavailable_cause};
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
/// Of that, kept from large fetches: a token that holds no more than a small
/// one does may still take it, so that theirs gets through.
const RESERVED: usize = 8 * STREAM_BYTES;
/// The most a token holds while it counts as fetching something small.
const SMALL: usize = STREAM_BYTES + (1 << 20);
/// How many wide plans run at once, one of a token at most; the next one
/// waits. Each churns through buffers that the allocator may keep after they
/// are freed.
const WIDE_PLANS: usize = 2;
/// How long a plan waits for its place among them before it is refused.
pub(crate) const WIDE_WAIT: Duration = Duration::from_secs(30);
/// A plan is wide once a round reads this much of its segments, or once it
/// holds much.
pub(crate) const WIDE_ROUND: u64 = 1 << 20;
/// What the replica's plans may have in hand of trees and chunk lists at once,
/// read and being decoded. A round waits for its part of it.
const DECODING: usize = 128 << 20;
/// What of [`DECODING`] neither the wide plans between them nor one token's
/// plans take, so that the others are not kept behind their reads.
const NARROW_DECODING: usize = 32 << 20;
/// What a byte of a tree takes while it is read and decoded: the bytes twice,
/// its entries twice, and the walk's place for each.
const DECODED: usize = 8;
/// How long a reader may leave a frame.
pub(crate) const STALL: Duration = Duration::from_secs(60);
/// How long an ending may wait to be taken before the connection is closed.
pub(crate) const GRACE: Duration = Duration::from_secs(5);
/// The most tree entries one walk looks at: many times what a repository of a
/// million objects holds, and a few seconds of one core. Each round of reads
/// costs [`ROUND_COST`] of it too.
pub(crate) const WALK_WORK: u64 = 1 << 26;
/// What a round of reads costs of a plan's [`WALK_WORK`]. A walk takes a round
/// for each level it cannot see past, so a chain of trees about 4,000 deep is
/// the deepest a plan follows.
pub(crate) const ROUND_COST: u64 = 1 << 14;
/// The most work a walk does before it gives its place back and asks again,
/// short of one tree and its haves that take more, so that one of
/// [`WALK_WORK`] does not keep the others out of it.
pub(crate) const TURN: u64 = 1 << 20;
/// Between two looks at whether a stream may go on.
const JUDGE_EVERY: Duration = Duration::from_secs(1);

/// How many plans walk their trees at once: half the host's cores, so that the
/// other calls keep the rest.
pub(crate) fn walk_places() -> usize {
    std::thread::available_parallelism().map_or(1, |cores| (cores.get() / 2).max(1))
}

/// The bytes the streams hold, in all and by token.
struct Budget {
    most: usize,
    reserved: usize,
    held: Mutex<(usize, HashMap<String, usize>)>,
}

impl Budget {
    /// Whether one stream holding `bytes` fits when nothing else is held.
    fn fits_alone(&self, bytes: usize) -> bool {
        bytes <= self.most / 2 && (bytes <= SMALL || bytes <= self.most - self.reserved)
    }

    /// Counts `token` as holding `now` bytes where it held `before`; `false`,
    /// and nothing counted, when that is more than there is room for.
    fn change(&self, token: &str, before: usize, now: usize) -> bool {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        let (all, by_token) = &mut *held;
        let mine = by_token.get(token).copied().unwrap_or(0);
        let (all_after, mine_after) = (*all - before + now, mine - before + now);
        let open_to_it = if mine_after <= SMALL {
            self.most
        } else {
            self.most - self.reserved
        };
        if now > before && (all_after > open_to_it || mine_after > self.most / 2) {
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
    /// refuses it: for good where no wait would make room. Only the stream's
    /// task counts.
    pub(crate) fn holds(&self, bytes: usize) -> Result<(), Status> {
        let counted = self.count(bytes);
        if counted.is_err() {
            self.metrics.refused("fetch_memory", self.repository);
        }
        counted
    }

    /// [`Entry::holds`], for a count that refuses nothing when there is no
    /// room: `false` then, and the stream is counted as holding what it was.
    pub(crate) fn try_holds(&self, bytes: usize) -> bool {
        self.count(bytes).is_ok()
    }

    fn count(&self, bytes: usize) -> Result<(), Status> {
        let now = STREAM_BYTES.saturating_add(bytes);
        if !self.budget.fits_alone(now) {
            return Err(beyond("fetch_memory"));
        }
        let before = self.bytes.load(Ordering::Relaxed);
        if !self.budget.change(&self.caller.token_id, before, now) {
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

// What a fetch plan holds, and the order it takes it in. The rule: a stream
// that waits for a shared place holds nothing that another token waits for,
// beyond its token's share.
//
// 1. A stream's places (16 a token, 64 a repository) and the memory it is
//    counted as holding (half of `MEMORY` a token). Neither is waited for: a
//    stream with no room is refused.
// 2. A wide plan's place (`WIDE_PLANS`, one a token), held until the plan is
//    made.
// 3. A database read (half of them a token), for one query.
// 4. A round's part of the decoding memory, from before its bytes are read
//    until they are decoded (5 says when longer): the token's share (`DECODING` less
//    `NARROW_DECODING`), then the wide plans' part of it, then the replica's.
//    A wide plan holds the wide plans' part while it waits for the replica's,
//    where the other wide plan would wait in the same line behind it.
// 5. A place to walk in (half of `walk_places` a token, at least one), for one
//    turn of `TURN` work, or one tree that takes more. Its holder waits for
//    nothing. A stream waits for one with no part of the decoding memory where
//    what it decoded has room as its own memory. Where it has none, it keeps
//    the part for one turn, at most its token's share of `DECODING`.
//
// A bucket request waits for one of the client's 64 with a part in hand, and
// their holders wait for the bucket alone.

/// What one token's streams take turns at.
pub(crate) struct Turns {
    /// Its share of the database reads streams have under way.
    pub(crate) reads: Arc<Semaphore>,
    /// Its one place among the wide plans.
    pub(crate) wide: Arc<Semaphore>,
    /// Its share of the places to walk in.
    walk: Arc<Semaphore>,
    /// Its share of the memory for trees being decoded, in KiB.
    decoding: Arc<Semaphore>,
}

/// A stream's way to a place to walk its trees in.
#[derive(Clone)]
pub(crate) struct Walking {
    own: Arc<Semaphore>,
    all: Arc<Semaphore>,
}

impl Walking {
    /// A place, once there is one, held until dropped. A token waits for one of
    /// its share first, and the replica's go to those waiting in the order they
    /// came, so that they go round between tokens.
    pub(crate) async fn place(
        &self,
    ) -> Result<(OwnedSemaphorePermit, OwnedSemaphorePermit), Status> {
        let take = async |places: &Arc<Semaphore>| {
            let place = places.clone().acquire_owned().await;
            place.map_err(|_| unavailable(RETRY_AFTER_MS))
        };
        Ok((take(&self.own).await?, take(&self.all).await?))
    }
}

/// Why a stream ends before its last frame.
struct Ending {
    status: Status,
    /// The token stopped working, so its connection is not left long.
    token_ended: bool,
}

impl From<Status> for Ending {
    fn from(status: Status) -> Self {
        Self {
            status,
            token_ended: false,
        }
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
    fn judge(&self, caller: &Caller, repository: &str, method: &str) -> Result<(), Ending> {
        if let Some(age) = &self.age {
            if age.tokens.older_than(age.clock.boot_now(), age.limit) {
                return Err(unavailable_cause("tokens_unread", RETRY_AFTER_MS).into());
            }
            let now = system_time(age.clock.now_ms());
            if let Some(state) = age.tokens.state_now(&caller.token_id, now) {
                return Err(Ending {
                    status: AuthError::TokenInvalid { state }.status(),
                    token_ended: true,
                });
            }
        }
        self.authorizer
            .allow(
                caller,
                Resource::Repository(repository),
                Access::Read,
                method,
            )
            .map_err(|error| error.status().into())
    }

    /// Answers why the stream has to end, when it has to.
    async fn watch(&self, caller: &Caller, repository: RepoId, method: &str) -> Ending {
        let repository = repository.to_string();
        let mut ticks = interval(JUDGE_EVERY);
        loop {
            tokio::select! {
                () = self.ended.cancelled() => return unavailable(RETRY_AFTER_MS).into(),
                _ = ticks.tick() => {}
            }
            if let Err(ending) = self.judge(caller, &repository, method) {
                return ending;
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
    /// How many of `reads` one token's streams may have.
    own_reads: usize,
    /// The turns of each token that has a stream.
    turns: Mutex<HashMap<String, Weak<Turns>>>,
    /// The replica's memory for trees being decoded, in KiB.
    decoding: Arc<Semaphore>,
    /// What of it wide plans have between them.
    wide_decoding: Arc<Semaphore>,
    wide: Arc<Semaphore>,
    /// The places plans walk their trees in.
    pub(crate) walks: Arc<Semaphore>,
    /// How many of `walks` one token's plans may have.
    own_walks: usize,
    judge: Arc<Judge>,
    metrics: StoreMetrics,
    stall: Duration,
    grace: Duration,
    walk_work: u64,
    wide_wait: Duration,
    wide_round: u64,
}

/// The bounds a test shortens.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Bounds {
    pub(crate) memory: usize,
    pub(crate) stall: Duration,
    pub(crate) grace: Duration,
    pub(crate) walk_work: u64,
    pub(crate) reads: usize,
    pub(crate) wide_wait: Duration,
    pub(crate) wide_round: u64,
    pub(crate) walk_places: usize,
}

/// A stream's way to its part of the memory for trees being decoded, in KiB.
#[derive(Clone)]
pub(crate) struct Decoding {
    /// Its token's share.
    own: Arc<Semaphore>,
    /// What of the replica's the wide plans have between them.
    wide: Arc<Semaphore>,
    all: Arc<Semaphore>,
}

/// One read's part, given back when dropped.
pub(crate) struct Part {
    _own: OwnedSemaphorePermit,
    _wide: Option<OwnedSemaphorePermit>,
    _all: OwnedSemaphorePermit,
}

impl Decoding {
    /// A part for a read that spans `span` bytes and takes `bytes` of
    /// encodings from it, once there is one. A read that takes more than one
    /// token may have takes all of that, and leaves the others
    /// [`NARROW_DECODING`].
    pub(crate) async fn part(&self, bytes: usize, span: usize, wide: bool) -> Result<Part, Status> {
        // What lies between the encodings is held twice while it arrives.
        let taken = bytes.saturating_mul(DECODED);
        let taken = taken.saturating_add(span.saturating_mul(2));
        let kib = (taken.min(DECODING - NARROW_DECODING) >> 10).max(1);
        let kib = u32::try_from(kib).unwrap_or(u32::MAX);
        let take = async |places: &Arc<Semaphore>| {
            let part = places.clone().acquire_many_owned(kib).await;
            part.map_err(|_| unavailable(RETRY_AFTER_MS))
        };
        // In the order the places are listed in, above [`Turns`].
        let own = take(&self.own).await?;
        let wide = if wide {
            Some(take(&self.wide).await?)
        } else {
            None
        };
        Ok(Part {
            _own: own,
            _wide: wide,
            _all: take(&self.all).await?,
        })
    }
}

/// A stream that was let open, before its task.
pub(crate) struct Opened {
    pub(crate) entry: Arc<Entry>,
    pub(crate) reads: Arc<Semaphore>,
    pub(crate) turns: Arc<Turns>,
    pub(crate) decoding: Decoding,
    /// The places of wide plans.
    pub(crate) wide: Arc<Semaphore>,
    pub(crate) walking: Walking,
    pub(crate) wide_wait: Duration,
    pub(crate) wide_round: u64,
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
                reserved: RESERVED.min(bounds.memory / 4),
                held: Mutex::default(),
            }),
            reads: Arc::new(Semaphore::new(bounds.reads.max(1))),
            own_reads: (bounds.reads / 2).max(1),
            turns: Mutex::default(),
            decoding: Arc::new(Semaphore::new(DECODING >> 10)),
            wide_decoding: Arc::new(Semaphore::new((DECODING - NARROW_DECODING) >> 10)),
            wide: Arc::new(Semaphore::new(WIDE_PLANS)),
            walks: Arc::new(Semaphore::new(bounds.walk_places.max(1))),
            own_walks: (bounds.walk_places / 2).max(1),
            judge: Arc::new(judge),
            metrics,
            stall: bounds.stall,
            grace: bounds.grace,
            walk_work: bounds.walk_work,
            wide_wait: bounds.wide_wait,
            wide_round: bounds.wide_round,
        }
    }

    fn turns_of(&self, token_id: &str) -> Arc<Turns> {
        let mut all = self.turns.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(turns) = all.get(token_id).and_then(Weak::upgrade) {
            return turns;
        }
        all.retain(|_, turns| turns.strong_count() > 0);
        let turns = Arc::new(Turns {
            reads: Arc::new(Semaphore::new(self.own_reads)),
            wide: Arc::new(Semaphore::new(1)),
            walk: Arc::new(Semaphore::new(self.own_walks)),
            decoding: Arc::new(Semaphore::new((DECODING - NARROW_DECODING) >> 10)),
        });
        all.insert(token_id.to_owned(), Arc::downgrade(&turns));
        turns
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
        let turns = self.turns_of(&entry.caller.token_id);
        let walking = Walking {
            own: turns.walk.clone(),
            all: self.walks.clone(),
        };
        let decoding = Decoding {
            own: turns.decoding.clone(),
            wide: self.wide_decoding.clone(),
            all: self.decoding.clone(),
        };
        Ok(Opened {
            walking,
            decoding,
            turns,
            entry: Arc::new(entry),
            reads: self.reads.clone(),
            wide: self.wide.clone(),
            wide_wait: self.wide_wait,
            wide_round: self.wide_round,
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
    /// Set once the reader took no frame in `stall`.
    stalled: Arc<AtomicBool>,
}

fn stall(stalled: &AtomicBool) -> Status {
    stalled.store(true, Ordering::Relaxed);
    unavailable_cause("reader_stalled", RETRY_AFTER_MS)
}

/// A place in the channel, which is there once the reader took what was in it.
async fn place<'a, T>(
    sender: &'a mpsc::Sender<Item<T>>,
    longest: Duration,
    stalled: &AtomicBool,
) -> Result<mpsc::Permit<'a, Item<T>>, Status> {
    match timeout(longest, sender.reserve()).await {
        Ok(Ok(place)) => Ok(place),
        // The body is gone, and this task is about to be dropped.
        Ok(Err(_)) => Err(unavailable(RETRY_AFTER_MS)),
        Err(_) => Err(stall(stalled)),
    }
}

impl<T> Outlet<T> {
    /// Waits until the reader took the last frame, so that the next is not
    /// read before there is somewhere for it to go.
    pub(crate) async fn room(&self) -> Result<(), Status> {
        let room = place(&self.sender, self.stall, &self.stalled).await;
        room.map(drop)
    }

    pub(crate) async fn send(&self, frame: T) -> Result<(), Status> {
        place(&self.sender, self.stall, &self.stalled)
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
        let stalled = Arc::new(AtomicBool::new(false));
        let work = work(Outlet {
            sender: sender.clone(),
            stall,
            stalled: stalled.clone(),
        });
        tokio::spawn(async move {
            let finish = async {
                work.await?;
                place(&sender, stall, &stalled).await?.send(Item::Done);
                // The body is dropped once the reader took that too.
                let taken = timeout(stall, sender.closed()).await;
                taken.map_err(|_| self::stall(&stalled))
            };
            let Ending {
                status,
                token_ended,
            } = tokio::select! {
                () = sender.closed() => return,
                ending = judge.watch(&entry.caller, entry.repository, method) => ending,
                finished = finish => match finished {
                    Ok(()) => return,
                    Err(status) => status.into(),
                },
            };
            let stalled = stalled.load(Ordering::Relaxed);
            if stalled {
                entry.metrics.stream_stalled(entry.repository);
            }
            let _ = ended.set(status);
            let _ = sender.try_send(Item::Ended);
            // A reader that takes nothing, or whose token stopped working, is
            // not waited for. Any other may be busy with another stream of its
            // connection, and gets as long as it has for a frame.
            let longest = if stalled || token_ended { grace } else { stall };
            if timeout(longest, sender.closed()).await.is_err()
                && let Some(peer) = peer
                && peer.close()
            {
                entry.metrics.stream_closed_connection(entry.repository);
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

#[cfg(test)]
pub(crate) mod tests {
    use futures::FutureExt as _;
    use prometheus_client::registry::Registry;
    use reef_api::store::auth::{Scope, ScopeAuthorizer};

    use super::*;

    /// One token has half the places at most, and with one place, another
    /// token's plan walks before the first token's next.
    #[tokio::test]
    async fn the_places_to_walk_in_go_round_between_tokens() {
        let (one, other) = two_walkers(2);
        let held = one.place().now_or_never().expect("the first place");
        assert!(one.place().now_or_never().is_none(), "a token had both");
        assert!(other.place().now_or_never().is_some());
        drop(held);

        let (one, other) = two_walkers(1);
        let held = one.place().now_or_never().expect("the only place");
        let mut next = std::pin::pin!(one.place());
        let mut others = std::pin::pin!(other.place());
        assert!((&mut next).now_or_never().is_none());
        assert!((&mut others).now_or_never().is_none());
        drop(held);
        assert!((&mut next).now_or_never().is_none(), "ahead of the other");
        assert!(others.now_or_never().is_some());
    }

    /// Whether a walk of `walking`'s token has asked for a place and not given
    /// it back: it takes its token's share first, and goes into the replica's
    /// line with no step between. A test on one thread runs only while the walk
    /// waits, so one that holds the only place sees here that the walk is in
    /// line for it.
    pub(crate) fn asks_for_a_place(walking: &Walking) -> bool {
        walking.own.available_permits() == 0
    }

    fn two_walkers(walk_places: usize) -> (Walking, Walking) {
        let (one, other) = two_tokens(walk_places);
        (one.walking, other.walking)
    }

    /// A stream of each of two tokens, on a replica with so many places to
    /// walk in.
    pub(crate) fn two_tokens(walk_places: usize) -> (Opened, Opened) {
        two_tokens_with(walk_places, MEMORY)
    }

    /// [`two_tokens`], on a replica whose streams hold `memory` between them.
    pub(crate) fn two_tokens_with(walk_places: usize, memory: usize) -> (Opened, Opened) {
        let judge = Judge {
            age: None,
            authorizer: Arc::new(ScopeAuthorizer),
            ended: CancellationToken::new(),
        };
        let bounds = Bounds {
            memory,
            stall: STALL,
            grace: GRACE,
            walk_work: WALK_WORK,
            reads: 1,
            wide_wait: WIDE_WAIT,
            wide_round: WIDE_ROUND,
            walk_places,
        };
        let metrics = StoreMetrics::register(&mut Registry::default());
        let streams = Streams::new(judge, metrics, bounds);
        let open = |token: &str| {
            let caller = Caller {
                token_id: token.to_owned(),
                identity_id: None,
                scope: Scope::Read,
            };
            let opened = streams.open(caller, RepoId(1), "FetchObjects", None);
            opened.expect("a stream")
        };
        (open("one"), open("other"))
    }

    /// A read of the widest tree takes a part; one that takes more than a
    /// token may have takes all of that, and the token's next waits for it.
    #[tokio::test]
    async fn a_read_larger_than_a_token_s_share_takes_all_of_it_and_no_more() {
        let decoding = two_tokens(1).0.decoding;
        let free = |decoding: &Decoding| decoding.all.available_permits();
        let part = decoding.part(1 << 20, 2 << 20, false).await.unwrap();
        assert_eq!(free(&decoding), (DECODING >> 10) - (8 << 10) - (4 << 10));
        drop(part);
        let all = decoding.part(64 << 20, 64 << 20, false).await.unwrap();
        assert_eq!(free(&decoding), NARROW_DECODING >> 10);
        let next = timeout(Duration::from_millis(100), decoding.part(1, 1, false)).await;
        assert!(next.is_err(), "a part beside all of its share");
        drop(all);
        let _small = decoding.part(0, 0, false).await.unwrap();
        assert_eq!(free(&decoding), (DECODING >> 10) - 1);
    }

    /// However many parts one token's streams ask for, another's takes one at
    /// once.
    #[tokio::test]
    async fn one_token_s_parts_leave_another_room() {
        let (one, other) = two_tokens(1);
        let mut held = Vec::new();
        // Each takes 10 MiB.
        while let Some(part) = one.decoding.part(1 << 20, 1 << 20, false).now_or_never() {
            held.push(part.unwrap());
        }
        assert_eq!(held.len(), 9, "96 MiB of 128");
        let theirs = other.decoding.part(1 << 20, 1 << 20, false).now_or_never();
        assert!(theirs.is_some_and(|part| part.is_ok()), "it waits");
    }

    /// However much wide plans read, a part is left that the others take at
    /// once.
    #[tokio::test]
    async fn wide_plans_leave_the_others_a_part() {
        let (one, other) = two_tokens(1);
        let (decoding, theirs) = (one.decoding, other.decoding);
        let wide = decoding.part(64 << 20, 64 << 20, true).await.unwrap();
        assert_eq!(decoding.all.available_permits(), NARROW_DECODING >> 10);
        let second = timeout(Duration::from_millis(100), theirs.part(1, 1, true)).await;
        assert!(second.is_err(), "a second wide part beside all they have");
        let narrow = timeout(Duration::from_millis(100), theirs.part(1 << 20, 0, false)).await;
        assert!(narrow.is_ok_and(|part| part.is_ok()), "a narrow part waits");
        drop(wide);
    }
}
