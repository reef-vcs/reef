//! `FetchObjects` and `FetchCommits` (ADR 0127 decision 8; ADR 0129 decisions
//! 5, 9 and 13).
//!
//! A stream is planned, then sent. The plan is the ids it will carry, made
//! from rows, with the bytes of trees and chunk lists alone, so that the first
//! frame lists what is missing and the last says so, as `MemoryStore`'s do.
//! Then the bytes of a frame at a time are read, each object hashed again. No
//! step holds a database connection while it waits for the bucket or for the
//! reader.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use reef_api::store::v1;
use reef_objects::{Kind, ObjectId};
use reef_store_core::errors::{beyond, exhausted, unavailable};
use reef_store_core::fetch::{
    Commit, CommitPlanner, Emit, Frame, ObjectFramer, Read, ReadAhead, Resume, ResumeTokens,
    TreeWalker, ValidFetchCommits, ValidFetchObjects, list_bytes,
};
use reef_store_core::limits::MAX_PART;
use reef_store_core::names::RepoId;
use reef_store_core::tokens::Fingerprint;
use tokio::sync::{AcquireError, OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout;
use tonic::Status;
use tonic::codegen::BoxStream;

use super::reader::MERGE_GAP;
use super::{RETRY_AFTER_MS, Replica};
use crate::db::objects::{self, Stored};
use crate::owner::STEP_LIMIT;
use crate::segment::SegmentId;
use crate::streams::{Decoding, Entry, Opened, Outlet, Part, ROUND_COST, TURN, Turns, Walking};

#[cfg(test)]
mod walk_probe;

/// The object bytes of one frame, short of an object that is larger. A stream
/// has several messages' worth of buffers under way, each as large as its
/// largest, so this is a sixth of what a client takes.
const FRAME_BYTES: usize = 512 << 10;
/// The most objects whose bytes are read together, and the most bytes of
/// their segments that read may take, gaps between them included. Each read is a
/// round trip to the bucket, so a million small files must not take a million
/// of them.
const GROUP: usize = 1_024;
const GROUP_SPAN: usize = 2 << 20;
/// The rows one query of the sending reads.
const ROWS: usize = 1_000;
/// The most one round of the planning reads of its segments, the gaps between
/// its trees and chunk lists included, at least one object's.
const ROUND_SPAN: usize = 8 << 20;
/// When Postgres ends a query of a commit plan: before the replica gives it up,
/// so that it holds its place until it has ended.
const QUERY_ENDS: Duration = STEP_LIMIT.saturating_sub(Duration::from_secs(1));
/// A commit plan is wide too once it has looked at this much, which a walk to
/// a branch point far below the haves does while it holds little.
const WIDE_LOOKED: u64 = 1 << 19;
/// A plan is wide once it holds this much: more than the trees a walk keeps
/// ahead of itself.
const WIDE_HELD: usize = 24 << 20;

/// What a stream will carry.
#[derive(Default)]
struct Plan {
    items: Vec<ObjectId>,
    missing: Vec<ObjectId>,
    unknown_haves: Vec<ObjectId>,
}

impl Plan {
    fn bytes(&self) -> usize {
        (self.items.capacity() + self.missing.capacity() + self.unknown_haves.capacity())
            * size_of::<ObjectId>()
    }
}

/// What one round of a walk's plan does about the ids it wants.
struct Round {
    /// Those the store lacks.
    absent: Vec<ObjectId>,
    /// Those the walk only has to know are stored.
    leaves: Vec<ObjectId>,
    /// The trees and chunk lists read now, their bytes, and what the reader
    /// reads for them.
    chosen: HashMap<ObjectId, Stored>,
    bytes: usize,
    span: Span,
}

impl Round {
    fn of(walks: bool, wanted: Vec<ObjectId>, rows: &HashMap<ObjectId, Stored>) -> Self {
        let mut round = Self {
            absent: Vec::new(),
            leaves: Vec::new(),
            chosen: HashMap::new(),
            bytes: 0,
            span: Span::default(),
        };
        for id in wanted {
            match rows.get(&id) {
                None => round.absent.push(id),
                Some(row) if walks && matches!(row.facts.kind, Kind::Tree | Kind::ChunkList) => {
                    // One past the bound is asked for again.
                    if round.chosen.is_empty() || round.span.with(row) <= ROUND_SPAN {
                        round.span.add(row);
                        round.bytes += row.size as usize;
                        round.chosen.insert(id, *row);
                    }
                }
                Some(_) => round.leaves.push(id),
            }
        }
        round
    }
}

/// What a round read, for the walk to be fed: each tree and chunk list with
/// its encoding, if it has one, the ids only known to be stored, and the part
/// of the decoding memory the encodings are in.
#[derive(Default)]
struct RoundRead {
    fed: Vec<(ObjectId, Option<Arc<[u8]>>)>,
    leaves: Vec<ObjectId>,
    part: Option<Part>,
}

/// Feeds `walker` what was read, and walks it into `plan` until it wants more,
/// which is answered, or its work is past `most`. It walks a [`TURN`] of work
/// at a time, or one tree where that takes more, each in a place of its own, so
/// that those waiting for one go in between. Looking ahead takes as long as
/// walking, so it is done in a place too, and in one of its own after much
/// walking, unless the stream still holds its part.
///
/// Decoding needs no place. What the round decoded is counted as the stream's
/// memory, and the part it was read into is given back, so that a stream that
/// waits for a place holds none. Where the count has no room, the part stays
/// for one turn of the walk, which drops what it walked, and the count after
/// it, or the caller's after a walk that took no more, is the one that refuses.
async fn walk_on(
    walking: &Walking,
    entry: &Arc<Entry>,
    mut walker: TreeWalker,
    mut plan: Plan,
    read: RoundRead,
    most: u64,
) -> Result<(TreeWalker, Plan, Vec<ObjectId>), Status> {
    let RoundRead { fed, leaves, part } = read;
    let held;
    (walker, held) = off_thread(entry, move || {
        for (id, encoding) in fed {
            walker.feed(id, encoding.as_deref());
        }
        for id in leaves {
            walker.feed_leaf(id);
        }
        (walker, part)
    })
    .await?;
    let counted = entry.try_holds(plan.bytes() + walker.held_bytes());
    let mut held = held.filter(|_| !counted);
    loop {
        // Held until the turn ends, whatever becomes of its stream.
        let place = walking.place().await?;
        let with_part = held.is_some();
        let wanted;
        (walker, plan, wanted) = off_thread(entry, move || {
            let _place = place;
            let from = walker.work();
            walker.stop_past(most.min(from.saturating_add(TURN)));
            while let Some(emit) = walker.next() {
                match emit {
                    Emit::Object(id) => plan.items.push(id),
                    Emit::Missing(id) => plan.missing.push(id),
                }
            }
            let spent = walker.work() - from;
            // With a part in hand it looks ahead now, which drops what was
            // walked before the count.
            let long = spent > TURN / 16 && !with_part;
            let again = walker.work() <= most && (walker.stopped() || long);
            let wanted = (!again).then(|| walker.wants());
            (walker, plan, wanted)
        })
        .await?;
        if let Some(wanted) = wanted {
            return Ok((walker, plan, wanted));
        }
        // The part was for one turn: what is left has to have room now.
        if held.take().is_some() {
            entry.holds(plan.bytes() + walker.held_bytes())?;
        }
    }
}

/// What a stream's task works with.
struct Fetch {
    replica: Arc<Replica>,
    entry: Arc<Entry>,
    reads: Arc<Semaphore>,
    /// What the token's streams take turns at, its share of `reads` among it.
    turns: Arc<Turns>,
    decoding: Decoding,
    wide: Arc<Semaphore>,
    walking: Walking,
    wide_wait: Duration,
    wide_round: u64,
    walk_work: u64,
}

/// Runs `work`, which takes the processor, off the threads that serve. It
/// holds `entry` until it ends, whatever becomes of its stream.
async fn off_thread<T: Send + 'static>(
    entry: &Arc<Entry>,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Status> {
    let entry = entry.clone();
    tokio::task::spawn_blocking(move || {
        let done = work();
        drop(entry);
        done
    })
    .await
    .map_err(|error| {
        tracing::error!(error = %error, "a fetch's plan did not finish");
        unavailable(RETRY_AFTER_MS)
    })
}

impl Fetch {
    fn repository(&self) -> RepoId {
        self.entry.repository()
    }

    /// Reads rows in a task of its own, so that a stream that ends meanwhile
    /// does not cost its connection.
    async fn read_rows<T: Send + 'static>(
        &self,
        read: impl FnOnce(Arc<Replica>) -> futures::future::BoxFuture<'static, Result<T, Status>>
        + Send
        + 'static,
    ) -> Result<T, Status> {
        // The token's place first, so that one waiting for it holds no other.
        let turn = async |places: &Arc<Semaphore>| {
            let place = places.clone().acquire_owned().await;
            place.map_err(|_| unavailable(RETRY_AFTER_MS))
        };
        let places = (turn(&self.turns.reads).await?, turn(&self.reads).await?);
        let (replica, entry) = (self.replica.clone(), self.entry.clone());
        tokio::spawn(async move {
            let _held = (places, entry);
            read(replica).await
        })
        .await
        .map_err(|_| unavailable(RETRY_AFTER_MS))?
    }

    /// The token's place among the wide plans and one of the replica's, held
    /// until the plan is made. No holder waits for a reader.
    async fn wide_place(&self) -> Result<(OwnedSemaphorePermit, OwnedSemaphorePermit), Status> {
        let places = async {
            let own = self.turns.wide.clone().acquire_owned().await?;
            let all = self.wide.clone().acquire_owned().await?;
            Ok((own, all))
        };
        let Ok(places) = timeout(self.wide_wait, places).await else {
            self.replica
                .metrics
                .refused("fetch_wide", self.repository());
            return Err(exhausted("fetch_wide", RETRY_AFTER_MS));
        };
        places.map_err(|_: AcquireError| unavailable(RETRY_AFTER_MS))
    }

    /// Refuses a plan that has looked at more than it may.
    fn walked(&self, work: u64) -> Result<(), Status> {
        if work <= self.walk_work {
            return Ok(());
        }
        self.replica
            .metrics
            .refused("fetch_walk", self.repository());
        Err(beyond("fetch_walk"))
    }

    async fn rows(&self, ids: Vec<ObjectId>) -> Result<HashMap<ObjectId, Stored>, Status> {
        let repo = self.repository();
        self.read_rows(move |replica| {
            Box::pin(async move {
                let rows = replica.reader.rows(repo, &ids).await;
                rows.map_err(|error| replica.unread(error))
            })
        })
        .await
    }

    /// What one query of the planning answers, counted as it arrives beside
    /// the `held` bytes of the plan.
    async fn ancestors(
        &self,
        read: Read,
        held: usize,
    ) -> Result<Vec<(ObjectId, Option<Commit>)>, Status> {
        let repo = self.repository();
        let entry = self.entry.clone();
        self.read_rows(move |replica| {
            Box::pin(async move {
                let answer = replica.pool.read_in_transaction(async |client| {
                    let (mut found, mut lists) = (Vec::new(), 0);
                    let mut refused = None;
                    objects::ancestors(client, repo, &read, QUERY_ENDS, |rows| {
                        let new = rows.iter().map(|(_, row)| list_bytes(row.as_ref()));
                        lists += new.sum::<usize>();
                        found.extend(rows);
                        let taken = found.capacity() * size_of::<(ObjectId, Option<Commit>)>();
                        refused = entry.holds(held + taken + lists).err();
                        refused.is_none()
                    })
                    .await?;
                    Ok(refused.map_or(Ok(found), Err))
                });
                answer.await.map_err(|error| replica.failed(error))?
            })
        })
        .await
    }

    async fn encodings(
        &self,
        rows: &HashMap<ObjectId, Stored>,
    ) -> Result<HashMap<ObjectId, Arc<[u8]>>, Status> {
        let read = self.replica.reader.bytes(self.repository(), rows).await;
        read.map_err(|error| self.replica.unread(error))
    }

    async fn plan_objects(&self, valid: ValidFetchObjects) -> Result<Plan, Status> {
        // A request may carry megabytes of prefixes.
        let prefixes = &valid.prefixes;
        let asked = valid.ids.len() * size_of::<ObjectId>()
            + prefixes
                .iter()
                .map(|prefix| prefix.len() + size_of::<String>())
                .sum::<usize>();
        self.entry.holds(asked)?;
        // Without a closure the walk asks only whether each id is stored.
        let walks = valid.closure != v1::Closure::Unspecified;
        let mut walker = off_thread(&self.entry, move || TreeWalker::new(&valid)).await?;
        let mut plan = Plan::default();
        let mut fed: Vec<(ObjectId, Option<Arc<[u8]>>)> = Vec::new();
        let mut leaves = Vec::new();
        // Held from before a round's bytes are read until they are decoded.
        let mut part = None;
        let mut wide = None;
        let mut rounds = 0_u64;
        loop {
            let most = self.walk_work.saturating_sub(rounds * ROUND_COST);
            let wanted;
            (walker, plan, wanted) = walk_on(
                &self.walking,
                &self.entry,
                walker,
                plan,
                RoundRead {
                    fed,
                    leaves,
                    part: part.take(),
                },
                most,
            )
            .await?;
            self.entry.holds(plan.bytes() + walker.held_bytes())?;
            rounds += u64::from(!wanted.is_empty());
            self.walked(walker.work() + rounds * ROUND_COST)?;
            if wanted.is_empty() {
                return Ok(plan);
            }
            let rows = self.rows(wanted.clone()).await?;
            // Before a byte is read, so that a tree left out costs only its row.
            let mut wanted = wanted;
            walker.leave_out(&mut wanted, |id| {
                let tree = rows.get(id).filter(|row| row.facts.kind == Kind::Tree);
                tree.map_or(0, |row| row.size)
            });
            let Round {
                absent,
                leaves: named,
                chosen,
                bytes,
                span,
            } = Round::of(walks, wanted, &rows);
            fed = absent.into_iter().map(|id| (id, None)).collect();
            leaves = named;
            // Before the part of `decoding`, in the order `streams.rs` lists.
            let large = span.bytes as u64 >= self.wide_round || walker.held_bytes() >= WIDE_HELD;
            if wide.is_none() && large {
                wide = Some(self.wide_place().await?);
            }
            if !chosen.is_empty() {
                part = Some(
                    self.decoding
                        .part(bytes, span.bytes, wide.is_some())
                        .await?,
                );
            }
            let mut read = self.encodings(&chosen).await?;
            // One the bucket lost or altered is fed as one not stored.
            fed.extend(chosen.into_keys().map(|id| (id, read.remove(&id))));
        }
    }

    async fn plan_commits(&self, valid: &ValidFetchCommits) -> Result<Plan, Status> {
        let mut planner = CommitPlanner::new(valid);
        let mut ahead = ReadAhead::new(valid);
        // The ids the plan asked for and the parents it was told of.
        let mut looked = 0_u64;
        // What `looked` was when the task last made way for others.
        let mut yielded = 0_u64;
        let mut rounds = 0_u32;
        let mut wide = None;
        while let Some(ids) = planner.wants() {
            // A round with no ids is a share of the planner's own work.
            if ids.is_empty() {
                tokio::task::yield_now().await;
            }
            for read in ahead.reads(&planner, &ids) {
                looked += ROUND_COST;
                self.walked(looked)?;
                let held = planner.held_bytes() + ahead.held_bytes();
                let rows = self.ancestors(read.clone(), held).await?;
                ahead.answered(&planner, &read, rows);
            }
            for id in ids {
                looked += 1;
                match ahead.take(id) {
                    Some(Some(commit)) => {
                        looked += commit.0.len() as u64;
                        planner.feed(id, Some(commit));
                    }
                    Some(None) => planner.feed_other(id),
                    None => planner.feed(id, None),
                }
                // One commit can name a thousand parents.
                if looked - yielded >= 1 << 14 {
                    yielded = looked;
                    tokio::task::yield_now().await;
                }
            }
            self.walked(looked)?;
            // Counted before a place is waited for, so that what the plan holds
            // meanwhile is bounded.
            self.entry
                .holds(planner.held_bytes() + ahead.held_bytes())?;
            let large = planner.held_bytes() >= WIDE_HELD || looked >= WIDE_LOOKED;
            if wide.is_none() && large {
                wide = Some(self.wide_place().await?);
            }
            rounds = rounds.wrapping_add(1);
            if rounds.is_multiple_of(256) {
                tokio::task::yield_now().await;
            }
        }
        off_thread(&self.entry, move || {
            let plan = planner.finish();
            Plan {
                items: plan.order,
                missing: plan.missing,
                unknown_haves: plan.unknown_haves,
            }
        })
        .await
    }

    /// Sends what `plan` holds from where `resume` says, as `message` shapes
    /// each frame.
    async fn send<T>(
        &self,
        outlet: &Outlet<T>,
        mut plan: Plan,
        resume: Option<Resume>,
        fingerprint: Fingerprint,
        message: impl Fn(Frame, String, bool) -> T,
    ) -> Result<(), Status> {
        let total = plan.items.len();
        let (tokens, start) = ResumeTokens::open(fingerprint, &plan.items, resume)?;
        let held = plan.bytes();
        self.entry.holds(held)?;
        let mut framer =
            ObjectFramer::new(match self.replica.frame_bytes.load(Ordering::Relaxed) {
                0 => FRAME_BYTES,
                set => set,
            });
        // The framer holds them now, and the charge above stands for them.
        framer.missing_all(std::mem::take(&mut plan.missing));
        framer.start_at(start);
        let mut sender = Sender {
            outlet,
            metrics: &self.replica.metrics,
            cut: self.replica.cut_after.load(Ordering::Relaxed),
            sent: 0,
            unknown_haves: plan
                .unknown_haves
                .iter()
                .map(|id| id.as_bytes().to_vec())
                .collect(),
            tokens,
            message,
        };
        let mut next = Place { at: start, total };
        for chunk in plan.items[start..].chunks(ROWS) {
            let rows = self.rows(chunk.to_vec()).await?;
            let mut rest = chunk;
            while !rest.is_empty() {
                let (group, after) = rest.split_at(group_len(rest, &rows));
                rest = after;
                outlet.room().await?;
                let chosen: HashMap<ObjectId, Stored> = group
                    .iter()
                    .filter_map(|id| Some((*id, *rows.get(id)?)))
                    .collect();
                let large: usize = chosen
                    .values()
                    .map(|row| row.size as usize)
                    .filter(|size| *size > MAX_PART)
                    .sum();
                // The reader copies what it read of it, to hash it apart.
                if large > 0 {
                    self.entry.holds(held + 2 * large)?;
                }
                let mut read = self.encodings(&chosen).await?;
                if large > 0 {
                    self.entry.holds(held + large)?;
                }
                for id in group {
                    next.at += 1;
                    if let (Some(row), Some(encoding)) = (chosen.get(id), read.remove(id)) {
                        let object = (*id, encoding, row.complete);
                        sender.object(&mut framer, object, &next).await?;
                    } else if let Some(frame) = framer.unreadable(*id) {
                        sender.frame(frame, false).await?;
                    }
                }
                if large > 0 {
                    self.entry.holds(held)?;
                }
                if sender.is_cut() {
                    return Ok(());
                }
            }
        }
        let mut owed = framer.finish();
        let last = owed.pop();
        for frame in owed {
            sender.frame(frame, false).await?;
        }
        if let Some(frame) = last {
            sender.frame(frame, true).await?;
        }
        Ok(())
    }
}

/// How far a stream is in its plan.
struct Place {
    /// The items sent or passed over, the one in hand among them.
    at: usize,
    total: usize,
}

/// What reading some of a repository's objects takes from its segments: the
/// ranges the reader asks for, which join objects under [`MERGE_GAP`] apart,
/// gaps included.
#[derive(Default)]
struct Span {
    /// Each segment's ranges, from where each starts to where it ends.
    ranges: HashMap<SegmentId, BTreeMap<u64, u64>>,
    bytes: usize,
}

/// The range that holds one more object, and the ranges it takes the place of.
struct Joined {
    range: (u64, u64),
    replaced: Vec<u64>,
    /// What the ranges of every segment come to then.
    bytes: usize,
}

impl Span {
    fn joined(&self, row: &Stored) -> Joined {
        let mut start = u64::from(row.offset);
        let mut end = start + u64::from(row.size);
        let (mut replaced, mut before) = (Vec::new(), 0);
        if let Some(ranges) = self.ranges.get(&row.segment) {
            let earlier = ranges.range(..=start).next_back();
            if let Some((&from, &to)) = earlier.filter(|(_, to)| start < **to + MERGE_GAP) {
                replaced.push(from);
                before += to - from;
                (start, end) = (from, end.max(to));
            }
            for (&from, &to) in ranges.range(u64::from(row.offset) + 1..) {
                if from >= end + MERGE_GAP {
                    break;
                }
                replaced.push(from);
                before += to - from;
                end = end.max(to);
            }
        }
        Joined {
            range: (start, end),
            replaced,
            bytes: self.bytes + usize::try_from(end - start - before).unwrap_or(usize::MAX),
        }
    }

    /// What it comes to once `row` is read too.
    fn with(&self, row: &Stored) -> usize {
        self.joined(row).bytes
    }

    fn add(&mut self, row: &Stored) {
        let joined = self.joined(row);
        let ranges = self.ranges.entry(row.segment).or_default();
        for from in joined.replaced {
            ranges.remove(&from);
        }
        ranges.insert(joined.range.0, joined.range.1);
        self.bytes = joined.bytes;
    }
}

/// How many of `ids`, from the first, have their bytes read together: a
/// frame's worth of objects, and no more than [`GROUP_SPAN`] of their
/// segments.
fn group_len(ids: &[ObjectId], rows: &HashMap<ObjectId, Stored>) -> usize {
    let (mut bytes, mut span, mut length) = (0, Span::default(), 0);
    for id in ids.iter().take(GROUP) {
        if let Some(row) = rows.get(id) {
            let size = row.size as usize;
            if length > 0 && (bytes + size > FRAME_BYTES || span.with(row) > GROUP_SPAN) {
                break;
            }
            bytes += size;
            span.add(row);
        }
        length += 1;
    }
    length
}

/// Puts one stream's frames into its outlet.
struct Sender<'a, T, M> {
    outlet: &'a Outlet<T>,
    metrics: &'a crate::metrics::StoreMetrics,
    /// A test's cut: the frames sent before the stream ends unfinished.
    cut: usize,
    sent: usize,
    unknown_haves: Vec<Vec<u8>>,
    tokens: ResumeTokens<'a>,
    message: M,
}

impl<T, M: Fn(Frame, String, bool) -> T> Sender<'_, T, M> {
    fn is_cut(&self) -> bool {
        self.sent >= self.cut
    }

    /// Packs one object, whole or in parts, and sends the frames that fills.
    async fn object(
        &mut self,
        framer: &mut ObjectFramer,
        (id, encoding, complete): (ObjectId, Arc<[u8]>, bool),
        place: &Place,
    ) -> Result<(), Status> {
        if encoding.len() <= MAX_PART {
            for frame in framer.push(id, encoding, complete) {
                self.frame(frame, false).await?;
            }
            return Ok(());
        }
        if let Some(frame) = framer.flush() {
            self.frame(frame, false).await?;
        }
        for (nth, data) in encoding.chunks(MAX_PART).enumerate() {
            let last = nth * MAX_PART + data.len() == encoding.len();
            let part = v1::ObjectPart {
                id: id.as_bytes().to_vec(),
                size: encoding.len() as u64,
                offset: (nth * MAX_PART) as u64,
                data: data.to_vec(),
                complete,
            };
            let frame = framer.part(part, last);
            let done = last && place.at == place.total && !framer.owes_missing();
            self.frame(frame, done).await?;
        }
        Ok(())
    }

    async fn frame(&mut self, mut frame: Frame, done: bool) -> Result<(), Status> {
        if self.is_cut() {
            return Ok(());
        }
        frame.unknown_have_ids = std::mem::take(&mut self.unknown_haves);
        let bytes: usize = frame.objects.iter().map(Vec::len).sum::<usize>()
            + frame
                .parts
                .iter()
                .map(|part| part.data.len())
                .sum::<usize>();
        self.metrics.stream_frames.inc();
        self.metrics.stream_bytes.inc_by(bytes as u64);
        let token = self.tokens.at(frame.resume_next);
        self.sent += 1;
        self.outlet.send((self.message)(frame, token, done)).await
    }
}

impl Replica {
    /// `FetchObjects`, for a request validated and a stream let open.
    pub(crate) fn fetch_objects(
        self: &Arc<Self>,
        opened: Opened,
        valid: ValidFetchObjects,
    ) -> BoxStream<v1::FetchObjectsResponse> {
        let fetch = Fetch {
            replica: self.clone(),
            entry: opened.entry.clone(),
            reads: opened.reads.clone(),
            turns: opened.turns.clone(),
            decoding: opened.decoding.clone(),
            wide: opened.wide.clone(),
            walking: opened.walking.clone(),
            wide_wait: opened.wide_wait,
            wide_round: opened.wide_round,
            walk_work: opened.walk_work,
        };
        opened.serve(move |outlet| async move {
            let (resume, fingerprint) = (valid.resume, valid.fingerprint);
            let plan = fetch.plan_objects(valid).await?;
            fetch
                .send(
                    &outlet,
                    plan,
                    resume,
                    fingerprint,
                    |frame, resume_token, done| v1::FetchObjectsResponse {
                        objects: frame.objects,
                        missing_ids: frame.missing_ids,
                        resume_token,
                        done,
                        complete: frame.complete,
                        parts: frame.parts,
                    },
                )
                .await
        })
    }

    /// `FetchCommits`, as [`Replica::fetch_objects`].
    pub(crate) fn fetch_commits(
        self: &Arc<Self>,
        opened: Opened,
        valid: ValidFetchCommits,
    ) -> BoxStream<v1::FetchCommitsResponse> {
        let fetch = Fetch {
            replica: self.clone(),
            entry: opened.entry.clone(),
            reads: opened.reads.clone(),
            turns: opened.turns.clone(),
            decoding: opened.decoding.clone(),
            wide: opened.wide.clone(),
            walking: opened.walking.clone(),
            wide_wait: opened.wide_wait,
            wide_round: opened.wide_round,
            walk_work: opened.walk_work,
        };
        opened.serve(move |outlet| async move {
            let plan = fetch.plan_commits(&valid).await?;
            fetch
                .send(
                    &outlet,
                    plan,
                    valid.resume,
                    valid.fingerprint,
                    |frame, resume_token, done| v1::FetchCommitsResponse {
                        commits: frame.objects,
                        missing_ids: frame.missing_ids,
                        unknown_have_ids: frame.unknown_have_ids,
                        resume_token,
                        done,
                        complete: frame.complete,
                        parts: frame.parts,
                    },
                )
                .await
        })
    }
}

#[cfg(test)]
mod tests {
    use futures::FutureExt as _;
    use reef_objects::{Entry as Named, EntryValue, Object, Tree};
    use reef_store_core::fetch::validate_fetch_objects;
    use tokio::task::{JoinHandle, yield_now};
    use tonic::Code;

    use super::*;
    use crate::streams::tests::{asks_for_a_place, two_tokens, two_tokens_with};

    /// Lets `walk` run until it is in line for the one place, which the test
    /// holds, or has ended, however long that takes.
    async fn until_in_line<T>(walking: &Walking, walk: &JoinHandle<T>) {
        while !walk.is_finished() && !asks_for_a_place(walking) {
            yield_now().await;
        }
    }

    /// A tree that names `file` by each of `names`, as a walk is fed it.
    fn fed(names: impl Iterator<Item = String>, file: ObjectId) -> (ObjectId, Option<Arc<[u8]>>) {
        let names: Vec<String> = names.collect();
        let entries = names
            .iter()
            .map(|name| Named {
                name,
                value: EntryValue::File {
                    id: file,
                    executable: false,
                    size: 1,
                },
                git_mode: None,
            })
            .collect();
        let mut bytes = Vec::new();
        Object::Tree(Tree { entries }).encode(&mut bytes);
        (ObjectId::of(&bytes), Some(bytes.into()))
    }

    /// A walk holds no part of the decoding memory while it waits for a place,
    /// one of much work lets another into its place between two turns, and it
    /// comes to the same plan.
    #[tokio::test]
    async fn a_long_walk_waits_with_no_part_and_gives_its_place_back_between_turns() {
        // Each tree costs the 16,000 entries of the haves beside it.
        let file = ObjectId::of(b"a file");
        let trees: Vec<_> = (0..200)
            .map(|at| fed(std::iter::once(format!("f{at}")), file))
            .collect();
        let haves: Vec<_> = (0..16)
            .map(|have| fed((0..1_000).map(|at| format!("h{have:02}{at:04}")), file))
            .collect();
        let raw = |fed: &[(ObjectId, Option<Arc<[u8]>>)]| {
            fed.iter().map(|(id, _)| id.as_bytes().to_vec()).collect()
        };
        let valid = validate_fetch_objects(&v1::FetchObjectsRequest {
            repository: "0000000000000001".to_owned(),
            ids: raw(&trees),
            closure: v1::Closure::Trees.into(),
            path_prefixes: Vec::new(),
            have_ids: raw(&haves),
            resume_token: String::new(),
        })
        .expect("a valid fetch");
        let (one, other) = two_tokens(1);
        // All of its token's share, which leaves no room for another as large.
        let share = async |decoding: &Decoding| decoding.part(64 << 20, 64 << 20, false).await;
        let read = RoundRead {
            fed: trees.into_iter().chain(haves).collect(),
            leaves: Vec::new(),
            part: Some(share(&one.decoding).await.expect("a part")),
        };
        let held = other.walking.place().await.expect("the only place");
        let walker = TreeWalker::new(&valid);
        let walking = one.walking.clone();
        let walk = tokio::spawn(async move {
            let plan = Plan::default();
            walk_on(&one.walking, &one.entry, walker, plan, read, u64::MAX).await
        });
        until_in_line(&walking, &walk).await;
        let theirs = share(&other.decoding).now_or_never();
        assert!(theirs.is_some(), "the walk waits for a place with its part");
        drop(theirs);
        drop(held);
        let between = other.walking.place().await;
        let between = between.expect("the place, after a turn");
        until_in_line(&walking, &walk).await;
        assert!(!walk.is_finished(), "walked all of it in one turn");
        drop(between);
        let (walker, plan, wanted) = walk.await.expect("the walk").expect("a plan");
        assert_eq!(wanted, Vec::new());
        assert_eq!(plan.items.len(), 200);
        assert!(walker.work() > 3 * TURN, "{}", walker.work());
    }

    /// A walk of four trees beside two haves of 300,000 entries, and its one
    /// round, read: no two of the trees fit one turn.
    fn beside_wide_haves() -> (TreeWalker, RoundRead) {
        let haves: Vec<_> = [b"h", b"i"]
            .map(|file| {
                let names = (0..300_000).map(|at| format!("{at:06}"));
                fed(names, ObjectId::of(file))
            })
            .into();
        let trees: Vec<_> = (0..4)
            .map(|at| fed(std::iter::once(format!("t{at}")), ObjectId::of(b"t")))
            .collect();
        let raw =
            |ids: &[(ObjectId, _)]| ids.iter().map(|(id, _)| id.as_bytes().to_vec()).collect();
        let valid = validate_fetch_objects(&v1::FetchObjectsRequest {
            repository: "0000000000000001".to_owned(),
            ids: raw(&trees),
            closure: v1::Closure::Trees.into(),
            path_prefixes: Vec::new(),
            have_ids: raw(&haves),
            resume_token: String::new(),
        })
        .expect("a valid fetch");
        let read = RoundRead {
            fed: trees.into_iter().chain(haves).collect(),
            leaves: Vec::new(),
            part: None,
        };
        (TreeWalker::new(&valid), read)
    }

    /// Between two turns a walk takes at most a turn's entries, or one tree
    /// and its haves, and it looks ahead after much walking in a turn of its
    /// own: another token's plan goes in between each.
    #[tokio::test]
    async fn another_plan_walks_between_the_trees_that_fill_a_turn() {
        let (walker, read) = beside_wide_haves();
        let (one, other) = two_tokens(1);
        let mut held = other.walking.place().await.expect("the only place");
        let walking = one.walking.clone();
        let walk = tokio::spawn(async move {
            let plan = Plan::default();
            walk_on(&one.walking, &one.entry, walker, plan, read, u64::MAX).await
        });
        let mut turns = 0;
        loop {
            until_in_line(&walking, &walk).await;
            if walk.is_finished() {
                break;
            }
            drop(held);
            held = other
                .walking
                .place()
                .await
                .expect("the place, after a turn");
            turns += 1;
        }
        let (walker, plan, _) = walk.await.expect("the walk").expect("a plan");
        assert_eq!(plan.items.len(), 4);
        assert!(
            walker.work() / 4 <= TURN,
            "{}: one tree a turn",
            walker.work()
        );
        assert_eq!(turns, 5, "one a tree, and one to look ahead after the last");
    }

    /// A walk with no room for what it decoded has its part for one turn: what
    /// is left then has to fit.
    #[tokio::test]
    async fn a_walk_with_no_room_has_its_part_for_one_turn() {
        let (walker, mut read) = beside_wide_haves();
        // Half a MiB for a stream beside what every one is counted as.
        let (one, other) = two_tokens_with(1, 9 << 20);
        let share = async |decoding: &Decoding| decoding.part(64 << 20, 64 << 20, false).await;
        read.part = Some(share(&one.decoding).await.expect("a part"));
        let plan = Plan::default();
        let done = walk_on(&one.walking, &one.entry, walker, plan, read, u64::MAX).await;
        let Err(status) = done else {
            panic!("walked on with no room");
        };
        assert_eq!(status.code(), Code::InvalidArgument, "{status}");
        let free = timeout(Duration::from_secs(1), share(&other.decoding)).await;
        assert!(free.is_ok(), "the part is still held");
    }

    /// Where what a round decoded has no room as its stream's memory, nothing
    /// is refused: the walk waits for its place with the part it was read
    /// into, and gives that back once the walk has dropped the trees.
    #[tokio::test]
    async fn a_walk_with_no_room_for_what_it_decoded_keeps_its_part() {
        let trees: Vec<_> = (0..100)
            .map(|at| {
                let names = (0..200).map(|file| format!("{at:03}-{file:03}"));
                fed(names, ObjectId::of(b"f"))
            })
            .collect();
        let valid = validate_fetch_objects(&v1::FetchObjectsRequest {
            repository: "0000000000000001".to_owned(),
            ids: trees.iter().map(|(id, _)| id.as_bytes().to_vec()).collect(),
            closure: v1::Closure::Trees.into(),
            path_prefixes: Vec::new(),
            have_ids: Vec::new(),
            resume_token: String::new(),
        })
        .expect("a valid fetch");
        // Half a MiB for a stream beside what every one is counted as.
        let (one, other) = two_tokens_with(1, 9 << 20);
        let share = async |decoding: &Decoding| decoding.part(64 << 20, 64 << 20, false).await;
        let read = RoundRead {
            fed: trees,
            leaves: Vec::new(),
            part: Some(share(&one.decoding).await.expect("a part")),
        };
        let held = other.walking.place().await.expect("the only place");
        let walker = TreeWalker::new(&valid);
        let walking = one.walking.clone();
        let walk = tokio::spawn(async move {
            let plan = Plan::default();
            let done = walk_on(&one.walking, &one.entry, walker, plan, read, u64::MAX).await;
            (done, one.entry)
        });
        until_in_line(&walking, &walk).await;
        assert!(!walk.is_finished(), "walked without the place");
        let theirs = share(&other.decoding).now_or_never();
        assert!(theirs.is_none(), "the walk gave its part up with no room");
        drop(held);
        let (done, entry) = walk.await.expect("the walk");
        let (walker, plan, _) = done.expect("refused before it had walked");
        let after = entry.holds(plan.bytes() + walker.held_bytes());
        after.expect("room for what is left");
        let theirs = share(&other.decoding).now_or_never();
        assert!(theirs.is_some(), "the part is still held after the walk");
    }
}
