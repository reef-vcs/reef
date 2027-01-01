//! `FetchObjects` and `FetchCommits` (ADR 0127 decision 8; ADR 0129 decisions
//! 5, 9 and 13).
//!
//! A stream is planned, then sent. The plan is the ids it will carry, made
//! from rows, with the bytes of trees and chunk lists alone, so that the first
//! frame lists what is missing and the last says so, as `MemoryStore`'s do.
//! Then the bytes of a frame at a time are read, each object hashed again. No
//! step holds a database connection while it waits for the bucket or for the
//! reader.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use reef_api::store::v1;
use reef_objects::{Kind, ObjectId};
use reef_store_core::errors::{beyond, exhausted, unavailable};
use reef_store_core::fetch::{
    CommitPlanner, Emit, Frame, ObjectFramer, Resume, ResumeTokens, TreeWalker, ValidFetchCommits,
    ValidFetchObjects,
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
use crate::db::objects::{self, Commit, Stored};
use crate::owner::STEP_LIMIT;
use crate::segment::SegmentId;
use crate::streams::{Decoding, Entry, Opened, Outlet, ROUND_COST, Turns};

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
/// The most commits one query of the planning answers, and what the first one
/// does: each is four times the one before, so that a plan that stops at its
/// haves reads no more of a history than it comes to.
const ANCESTORS: usize = 10_000;
const FIRST_ANCESTORS: usize = 64;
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

/// Commits read for the plan and not yet asked for, `None` for an object that
/// is not a commit.
#[derive(Default)]
struct Ahead {
    rows: HashMap<ObjectId, Option<Commit>>,
    /// What the parent lists of `rows` hold.
    lists: usize,
}

impl Ahead {
    /// About what they hold in memory.
    fn bytes(&self) -> usize {
        self.rows.capacity() * size_of::<(ObjectId, Option<Commit>)>() + self.lists
    }

    fn insert(&mut self, id: ObjectId, row: Option<Commit>) {
        self.lists += list_bytes(row.as_ref());
        if let Some(before) = self.rows.insert(id, row) {
            self.lists -= list_bytes(before.as_ref());
        }
    }

    #[allow(
        clippy::option_option,
        reason = "not read, and read as no commit, are told apart"
    )]
    fn remove(&mut self, id: ObjectId) -> Option<Option<Commit>> {
        let row = self.rows.remove(&id)?;
        self.lists -= list_bytes(row.as_ref());
        Some(row)
    }

    /// Forgets all but `ids`.
    fn keep(&mut self, ids: &[ObjectId]) {
        let kept: HashSet<&ObjectId> = ids.iter().collect();
        self.rows.retain(|id, _| kept.contains(id));
        let rows = self.rows.values();
        self.lists = rows.map(|row| list_bytes(row.as_ref())).sum();
    }
}

/// What a commit's parent list holds.
fn list_bytes(commit: Option<&Commit>) -> usize {
    commit.map_or(0, |(parents, _)| parents.capacity() * size_of::<ObjectId>())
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

    /// One query's commits from `ids` down, at most `limit`, counted as they
    /// arrive beside the `held` bytes of the plan.
    async fn ancestors(
        &self,
        ids: Vec<ObjectId>,
        limit: usize,
        held: usize,
    ) -> Result<Vec<(ObjectId, Option<Commit>)>, Status> {
        let repo = self.repository();
        let entry = self.entry.clone();
        self.read_rows(move |replica| {
            Box::pin(async move {
                let read = replica.pool.read_in_transaction(async |client| {
                    let (mut found, mut lists) = (Vec::new(), 0);
                    let mut refused = None;
                    objects::ancestors(client, repo, &ids, limit, QUERY_ENDS, |rows| {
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
                read.await.map_err(|error| replica.failed(error))?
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
            // Looking ahead takes as long as walking, so it is done here too.
            let wanted;
            (walker, plan, wanted) = off_thread(&self.entry, move || {
                for (id, encoding) in fed {
                    walker.feed(id, encoding.as_deref());
                }
                for id in leaves {
                    walker.feed_leaf(id);
                }
                while let Some(emit) = walker.next() {
                    match emit {
                        Emit::Object(id) => plan.items.push(id),
                        Emit::Missing(id) => plan.missing.push(id),
                    }
                }
                let wanted = walker.wants();
                (walker, plan, wanted)
            })
            .await?;
            drop(part.take());
            self.entry.holds(plan.bytes() + walker.held_bytes())?;
            rounds += u64::from(!wanted.is_empty());
            self.walked(walker.work() + rounds * ROUND_COST)?;
            if wanted.is_empty() {
                return Ok(plan);
            }
            let rows = self.rows(wanted.clone()).await?;
            (fed, leaves) = (Vec::new(), Vec::new());
            let mut chosen = HashMap::new();
            let (mut bytes, mut span) = (0, Span::default());
            for id in wanted {
                match rows.get(&id) {
                    None => fed.push((id, None)),
                    Some(row)
                        if walks && matches!(row.facts.kind, Kind::Tree | Kind::ChunkList) =>
                    {
                        // One past the bound is asked for again.
                        if chosen.is_empty() || span.with(row) <= ROUND_SPAN {
                            span.add(row);
                            bytes += row.size as usize;
                            chosen.insert(id, *row);
                        }
                    }
                    Some(_) => leaves.push(id),
                }
            }
            // Before the part of `decoding`, whose holders wait for nothing.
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
        let mut ahead = Ahead::default();
        let mut limit = FIRST_ANCESTORS;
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
            let unread: Vec<ObjectId> = ids
                .iter()
                .filter(|id| !ahead.rows.contains_key(id))
                .copied()
                .collect();
            if !unread.is_empty() {
                if ahead.rows.len() > 4 * ANCESTORS {
                    ahead.keep(&ids);
                }
                // A query answers the ids asked about before their ancestors,
                // so no more of them than it may answer.
                for some in unread.chunks(ANCESTORS / 2) {
                    looked += ROUND_COST;
                    let held = planner.held_bytes() + ahead.bytes();
                    let most = limit.max(2 * some.len());
                    for (id, row) in self.ancestors(some.to_vec(), most, held).await? {
                        ahead.insert(id, row);
                    }
                    limit = ANCESTORS.min(4 * limit);
                }
            }
            for id in ids {
                looked += 1;
                match ahead.remove(id) {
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
            let large = planner.held_bytes() >= WIDE_HELD || looked >= WIDE_LOOKED;
            if wide.is_none() && large {
                wide = Some(self.wide_place().await?);
            }
            self.entry.holds(planner.held_bytes() + ahead.bytes())?;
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
    use super::*;

    /// What is read ahead of a plan is counted with its parent lists, which
    /// are most of it.
    #[test]
    fn commits_read_ahead_are_counted_with_their_parents() {
        let parents = vec![ObjectId::ROOT_COMMIT; 1_024];
        let mut ahead = Ahead::default();
        for nth in 0..100_u32 {
            let id = ObjectId::of(&nth.to_le_bytes());
            ahead.insert(id, Some((parents.clone(), None)));
        }
        let lists = 100 * 1_024 * size_of::<ObjectId>();
        assert!(ahead.bytes() >= lists, "{}", ahead.bytes());
        let id = ObjectId::of(&7_u32.to_le_bytes());
        assert!(ahead.remove(id).is_some());
        ahead.keep(&[ObjectId::of(&8_u32.to_le_bytes())]);
        assert_eq!(ahead.lists, 1_024 * size_of::<ObjectId>());
    }
}
