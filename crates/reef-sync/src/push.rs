//! Pushing a ref, and everything it reaches, from a local cache to a store
//! (R4.03 PR 10b, ADR 0127 decisions 7, 9 and 12).
//!
//! Objects go children first and the ref moves last, in the one call that
//! also deletes the push's staging bookmarks. A push that is cut off is run
//! again: it reads the ref first, and when the ref is already at the new
//! commit it only cleans up.
//!
//! A push marks nothing `on_store`. A `COMPLETE` answer is promised for about
//! a day only, so the marks are the caller's to set, from [`Pushed`].

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;

use reef_api::store::v1;
use reef_error::{Classify, ErrorKind};
use reef_objects::{Commit, Kind, Object, ObjectId, decode};
use reef_pack::{CacheError, Marks, ObjectCache, Reached, Walk};
use reef_store_core::limits::MAX_REF_UPDATES;
use reef_store_core::names::RefKey;

use crate::client::{Limits, ObjectState, RefUpdate, Repository, Updated};
use crate::error::{BoxError, SyncError};

/// The bookmarks a push stages under. A store gives them no meaning; what
/// reads a store's refs ignores them.
const STAGING_PREFIX: &str = "reef/push/";
/// How many names a new staging bookmark tries before the push gives up.
const NAME_ATTEMPTS: usize = 8;
/// The most staging bookmarks remembered below one commit. A head whose are
/// all taken by other heads starts another.
const NEAREST: usize = 16;

/// The id of one staging bookmark, `reef/push/<16 hex digits>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PushId(pub u64);

impl PushId {
    /// The bookmark this id names.
    pub fn bookmark(self) -> String {
        format!("{STAGING_PREFIX}{:016x}", self.0)
    }

    fn update(self, expected: Option<ObjectId>, new: Option<ObjectId>) -> RefUpdate {
        update(RefKey::Bookmark(self.bookmark()), expected, new)
    }
}

/// What a push keeps with its caller.
///
/// One value stands for one ref of one remote, and the caller runs the pushes
/// of that ref one at a time.
pub trait PushHost: Send + Sync {
    /// The ids saved by pushes of this ref and not forgotten since.
    ///
    /// One can stay saved after a push succeeded: its create may still be on
    /// its way, because no run has seen a bookmark under it, or because a run
    /// that found none staged under it again. A later push deletes the
    /// bookmark if it landed, and stages under the id before it makes
    /// another.
    fn staging_ids(&self) -> Result<Vec<PushId>, BoxError>;

    /// Saves `id`, durably: the bookmark it names is created next, and a
    /// crash must leave no bookmark that nothing names.
    fn save_staging_id(&self, id: PushId) -> Result<(), BoxError>;

    /// A bookmark is about to be created or moved under `id`, which is saved
    /// already: what ages ids by when they were saved starts `id`'s age again,
    /// since the store ages the bookmark by when it last moved.
    fn staging_under(&self, id: PushId) -> Result<(), BoxError>;

    /// The store has no bookmark of this push's under these ids any more.
    fn forget_staging_ids(&self, ids: &[PushId]) -> Result<(), BoxError>;

    /// Clears the cache's `on_store` marks: the store lacks an object a mark
    /// said it held. The objects are walked again, marks ignored, only after
    /// this returns.
    fn clear_marks(&self) -> Result<(), BoxError>;

    /// An id for a new staging bookmark.
    fn new_staging_id(&self) -> PushId {
        PushId(rand::random())
    }
}

/// One ref to move, and where from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Push {
    /// The bookmark or change ref.
    pub key: RefKey,
    /// Where the caller last saw the ref on the store; `None`: it did not
    /// exist. Never a value just read from the store, or every push would
    /// overwrite whatever another writer did.
    pub expected: Option<ObjectId>,
    /// The commit the ref is to name.
    pub new: ObjectId,
    /// Moves the ref even where the move is neither forward nor a rewrite of
    /// the same change. `expected` must still hold.
    pub force: bool,
    /// The description of the store operations, at most 1 KiB.
    pub description: String,
    /// Their `reef-agent` value.
    pub agent: String,
}

/// What a push that succeeded tells its caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pushed {
    /// The epoch of the store's answer that the ref is at [`Push::new`].
    pub epoch: u64,
    /// The objects the ref reaches that no mark covered, each after what it
    /// references. The store holds them all, as of that answer: the caller
    /// may mark them `on_store`, if it is still at `epoch` and nothing else
    /// has cleared the marks since before this push.
    ///
    /// One narrow case lists objects that are gone: the answer was lost, and
    /// before the log was read another writer moved the ref away and the
    /// store collected them.
    pub reached: Vec<ObjectId>,
    /// The commits among [`Pushed::reached`].
    pub commits: Vec<ObjectId>,
}

/// Why a push failed. The ref may have moved all the same, when the answer
/// was lost or saving the caller's state failed afterwards; running the same
/// push again finishes it.
///
/// A known limit: if that run moved the ref and another writer has since put
/// it back to [`Push::expected`], running the push again moves it again and
/// undoes theirs. One run never does this; two runs cannot be told apart.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PushError {
    /// The bookmark is one a push stages under.
    #[error("{0:?} is under reef/push/, which a push uses to stage objects")]
    ReservedName(String),
    /// [`Push::new`] is the root commit, which a store holds no object for.
    #[error("cannot push the root commit: a ref on a store needs a commit of its own")]
    RootCommit,
    /// A staging bookmark of this push was changed by something else while the
    /// push used it. The store did not refuse [`Push::key`] for this.
    #[error(
        "a staging bookmark under reef/push/ changed under the push, not the ref being pushed; run the push again: {moved}"
    )]
    StagingMoved {
        /// The bookmarks, and where the store has them when it said so.
        moved: String,
    },
    /// The move is neither forward nor a rewrite of the same change, and was
    /// not forced.
    #[error(
        "moving from {} to {} is neither a fast-forward nor a rewrite of the same change; force the push to move anyway",
        .expected.hex(),
        .new.hex()
    )]
    NotFastForward {
        /// Where the ref is.
        expected: ObjectId,
        /// Where it was to go.
        new: ObjectId,
    },
    /// The ref is at a commit the cache does not hold, and the move is no
    /// fast-forward through what it does hold, so whether it rewrites the
    /// same change cannot be told.
    #[error(
        "the ref is at {}, which is not held here, so whether moving it to {} rewrites the same change cannot be told; fetch it, or force the push",
        .expected.hex(),
        .new.hex()
    )]
    ExpectedNotHeld {
        /// Where the ref is.
        expected: ObjectId,
        /// Where it was to go.
        new: ObjectId,
    },
    /// The id of a commit names another kind of object.
    #[error("{} is not a commit", .0.hex())]
    NotACommit(ObjectId),
    /// The store still lacks objects after everything was sent again, or
    /// holds some of the wrong kind or size, which sending cannot mend.
    #[error(
        "the store lacks {missing_count} objects the push reaches{}{}",
        listed(": ", .missing),
        listed("; of the wrong kind or size: ", .invalid)
    )]
    ObjectsMissing {
        /// The first missing ids.
        missing: Vec<ObjectId>,
        /// The first ids of objects of the wrong kind or size.
        invalid: Vec<ObjectId>,
        /// How many ids are missing.
        missing_count: u64,
    },
    /// A quota is full and no uploaded commit is left to stage: the commit
    /// being sent brings more than the quota holds, alone or beside other
    /// uploads that no ref reaches. Running the push again keeps those of
    /// its own from expiring.
    #[error(
        "the store's {limit} quota is full and nothing is left to stage: commit {} brings {objects} objects of {bytes} bytes, and other uploads that no ref reaches may fill the quota too; raise the repository's quota with `reef-store quota set`, or wait a day without running the push again",
        .commit.hex()
    )]
    Quota {
        /// The quota's name.
        limit: String,
        /// The commit whose objects were being sent.
        commit: ObjectId,
        /// How many objects its closure adds.
        objects: usize,
        /// Their encodings' bytes.
        bytes: u64,
    },
    /// Every name tried for a staging bookmark was taken.
    #[error("no free name for a staging bookmark")]
    NoStagingName,
    /// The caller could not keep the push's state.
    #[error("cannot keep the push's state")]
    Host(#[source] BoxError),
    /// The local cache failed, or lacks an object the ref reaches.
    #[error(transparent)]
    Cache(#[from] CacheError),
    /// A call to the store failed.
    #[error(transparent)]
    Store(#[from] SyncError),
}

impl Classify for PushError {
    fn kind(&self) -> ErrorKind {
        match self {
            PushError::ReservedName(_) | PushError::RootCommit | PushError::NotACommit(_) => {
                ErrorKind::InvalidArgument
            }
            PushError::StagingMoved { .. }
            | PushError::NotFastForward { .. }
            | PushError::ExpectedNotHeld { .. }
            | PushError::ObjectsMissing { .. }
            | PushError::NoStagingName => ErrorKind::Conflict,
            PushError::Quota { .. } => ErrorKind::Unavailable,
            PushError::Host(_) => ErrorKind::Io,
            PushError::Cache(error) => error.kind(),
            PushError::Store(error) => error.kind(),
        }
    }
}

fn listed(before: &str, ids: &[ObjectId]) -> String {
    if ids.is_empty() {
        return String::new();
    }
    let ids: Vec<String> = ids.iter().map(ObjectId::hex).collect();
    format!("{before}{}", ids.join(", "))
}

fn update(key: RefKey, expected: Option<ObjectId>, new: Option<ObjectId>) -> RefUpdate {
    RefUpdate {
        key,
        expected,
        new,
        visibility: v1::Visibility::Unspecified,
    }
}

fn read(
    cache: &ObjectCache,
    id: ObjectId,
    referrer: Option<ObjectId>,
) -> Result<Arc<[u8]>, CacheError> {
    cache.get(&id)?.ok_or(CacheError::Absent { id, referrer })
}

fn commit(id: ObjectId, encoding: &[u8]) -> Result<Commit<'_>, PushError> {
    match decode(encoding).map_err(CacheError::from)? {
        Object::Commit(commit) => Ok(commit),
        _ => Err(PushError::NotACommit(id)),
    }
}

/// Refuses a move that is neither forward nor a rewrite of the same change.
fn may_move(
    cache: &ObjectCache,
    expected: Option<ObjectId>,
    new: ObjectId,
) -> Result<(), PushError> {
    let Some(expected) = expected else {
        return Ok(());
    };
    if expected == new || expected == ObjectId::ROOT_COMMIT {
        return Ok(());
    }
    let old = cache.get(&expected)?;
    if let Some(old) = &old {
        let tip = read(cache, new, None)?;
        if commit(expected, old)?.change_id == commit(new, &tip)?.change_id {
            return Ok(());
        }
    }
    let mut queue = VecDeque::from([(new, None)]);
    let mut seen = HashSet::new();
    while let Some((id, referrer)) = queue.pop_front() {
        if id == expected {
            return Ok(());
        }
        if id == ObjectId::ROOT_COMMIT || !seen.insert(id) {
            continue;
        }
        let encoding = read(cache, id, referrer)?;
        let parents = commit(id, &encoding)?.parents;
        queue.extend(parents.into_iter().map(|parent| (parent, Some(id))));
    }
    Err(match old {
        Some(_) => PushError::NotFastForward { expected, new },
        None => PushError::ExpectedNotHeld { expected, new },
    })
}

/// The commits on the store that this run has not staged.
#[derive(Default)]
struct Pending {
    /// Every commit ever added, so that each is staged once.
    seen: HashSet<ObjectId>,
    /// Those not staged since, with their parents.
    parents: BTreeMap<ObjectId, Vec<ObjectId>>,
    /// The keys of `parents`, each after its own parents.
    order: Vec<ObjectId>,
}

impl Pending {
    fn add(&mut self, cache: &ObjectCache, object: &Reached) -> Result<(), PushError> {
        if self.seen.insert(object.id) {
            let encoding = read(cache, object.id, object.referrer)?;
            let parents = commit(object.id, &encoding)?.parents;
            self.parents.insert(object.id, parents);
            self.order.push(object.id);
        }
        Ok(())
    }

    /// Everything added so far has been staged.
    fn staged(&mut self) {
        self.parents.clear();
        self.order.clear();
    }

    /// The commits no other pending commit descends from.
    fn heads(&self) -> Vec<ObjectId> {
        let below: HashSet<&ObjectId> = self.parents.values().flatten().collect();
        self.parents
            .keys()
            .filter(|commit| !below.contains(commit))
            .copied()
            .collect()
    }

    /// For each of `heads`, the nearest [`NEAREST`] of `lines` that it
    /// descends from through pending commits, nearest first: moving a
    /// bookmark from one of them to the head is a fast-forward. Nearest is by the number of steps, then by
    /// the order of the parents on the way. One pass, however many the heads.
    fn below(&self, heads: &[ObjectId], lines: &HashSet<ObjectId>) -> Vec<Vec<ObjectId>> {
        // Each commit's list, and what to add to its distances: a commit whose
        // one parent holds no line shares that parent's list.
        type Nearest = (Rc<Vec<(usize, ObjectId)>>, usize);
        let mut found: HashMap<ObjectId, Nearest> = HashMap::new();
        for commit in &self.order {
            let parents = &self.parents[commit];
            let nearest = match parents.as_slice() {
                [parent] if !lines.contains(parent) => found
                    .get(parent)
                    .map_or_else(Nearest::default, |(list, add)| (Rc::clone(list), add + 1)),
                _ => {
                    let mut all = Vec::new();
                    for parent in parents {
                        if lines.contains(parent) {
                            all.push((1, *parent));
                        }
                        if let Some((list, add)) = found.get(parent) {
                            all.extend(list.iter().map(|&(steps, line)| (steps + add + 1, line)));
                        }
                    }
                    // Stable: among equals, the earlier parent stays first.
                    all.sort_by_key(|&(steps, _)| steps);
                    let mut listed = HashSet::new();
                    all.retain(|&(_, line)| listed.insert(line));
                    // Else the lists take lines times merges of memory.
                    all.truncate(NEAREST);
                    (Rc::new(all), 0)
                }
            };
            found.insert(*commit, nearest);
        }
        heads
            .iter()
            .map(|head| {
                let list = found
                    .get(head)
                    .into_iter()
                    .flat_map(|(list, _)| list.iter());
                list.map(|&(_, line)| line).collect()
            })
            .collect()
    }
}

/// Where the batch starting at `todo[from]` ends: what one `PutObjects`
/// takes, so that a quota is met between calls. An object sent in parts is a
/// batch of its own.
fn batch_end(order: &[Reached], todo: &[usize], from: usize, limits: Limits) -> usize {
    let mut bytes = 0;
    let mut end = from;
    while end < todo.len() && end - from < limits.max_batch_entries {
        let len = order[todo[end]].raw_len as usize;
        let in_parts = len > limits.max_part_bytes;
        if end > from && (in_parts || bytes + len > limits.max_batch_bytes) {
            break;
        }
        bytes += len;
        end += 1;
        if in_parts {
            break;
        }
    }
    end
}

/// The commit whose objects were being sent at `order[at]`, and what it adds.
fn over_quota(order: &[Reached], at: usize, limit: String) -> PushError {
    let is_commit = |object: &Reached| object.kind == Kind::Commit;
    let end = order[at..]
        .iter()
        .position(is_commit)
        .map_or(order.len() - 1, |found| at + found);
    let start = order[..end]
        .iter()
        .rposition(is_commit)
        .map_or(0, |found| found + 1);
    let brought = &order[start..=end];
    PushError::Quota {
        limit,
        commit: order[end].id,
        objects: brought.len(),
        bytes: brought.iter().map(|object| u64::from(object.raw_len)).sum(),
    }
}

/// One run of one push.
struct Run<'a> {
    repository: &'a Repository,
    cache: &'a ObjectCache,
    host: &'a dyn PushHost,
    push: &'a Push,
    /// The ref has been seen at `push.new`: from then on it is never moved.
    holds: bool,
    /// This push's staging bookmarks on the store, and where each is.
    lines: BTreeMap<PushId, ObjectId>,
    /// Saved ids the store has no bookmark for.
    spare: Vec<PushId>,
    /// Ids a bookmark has been under. Only these are forgotten when the push
    /// ends: the create of any other may still be on its way.
    seen: HashSet<PushId>,
    /// Saved ids with no bookmark when this run first looked. They are not
    /// forgotten even when the run stages under one: the bookmark it then
    /// sees is its own, and the earlier create may still land.
    unproven: HashSet<PushId>,
    /// Bookmarks created again since the last upload.
    recreated: HashSet<PushId>,
}

impl Run<'_> {
    /// Where the ref is, and which of this push's staging bookmarks exist.
    async fn list(&self) -> Result<(Option<ObjectId>, BTreeMap<PushId, ObjectId>), SyncError> {
        let ids: Vec<PushId> = self.lines.keys().chain(&self.spare).copied().collect();
        let mut bookmarks: Vec<String> = ids.iter().map(|id| id.bookmark()).collect();
        let mut change_ids = Vec::new();
        match &self.push.key {
            RefKey::Bookmark(name) => bookmarks.push(name.clone()),
            RefKey::ChangeId(id) => change_ids.push(id.clone()),
        }
        let listed = self.repository.list_refs(&bookmarks, &change_ids).await?;
        let at: BTreeMap<RefKey, ObjectId> = listed
            .refs
            .into_iter()
            .map(|found| (found.key, found.commit))
            .collect();
        let lines = ids
            .into_iter()
            .filter_map(|id| Some((id, *at.get(&RefKey::Bookmark(id.bookmark()))?)))
            .collect();
        Ok((at.get(&self.push.key).copied(), lines))
    }

    fn keep(&mut self, lines: BTreeMap<PushId, ObjectId>) {
        let gone = self.lines.keys().filter(|id| !lines.contains_key(id));
        self.spare.extend(gone.copied());
        self.spare.retain(|id| !lines.contains_key(id));
        self.seen.extend(lines.keys());
        self.lines = lines;
    }

    fn set_line(&mut self, id: PushId, at: ObjectId) {
        self.seen.insert(id);
        self.lines.insert(id, at);
    }

    /// Reads the ref, and refuses one that is neither where the caller
    /// expects it nor already at the new commit.
    async fn read_refs(&mut self) -> Result<(), PushError> {
        let (current, lines) = self.list().await?;
        self.keep(lines);
        if current == Some(self.push.new) {
            self.holds = true;
        } else if self.holds || current != self.push.expected {
            let at = current.map(|id| id.hex()).unwrap_or_default();
            return Err(SyncError::RefMoved {
                moved: format!("{}={at}", self.push.key.label()),
            }
            .into());
        }
        Ok(())
    }

    async fn update(&self, updates: &[RefUpdate]) -> Result<Updated, SyncError> {
        self.repository
            .update_refs(updates, &self.push.description, &self.push.agent)
            .await
    }

    async fn attempt(&mut self, marks: Marks) -> Result<Pushed, PushError> {
        let Walk { order, marked } = self.cache.upload_order(&[self.push.new], marks)?;
        if !self.holds {
            self.check_marks(&marked).await?;
            self.upload(&order).await?;
        }
        let epoch = self.finish().await?;
        Ok(Pushed {
            epoch,
            reached: order.iter().map(|object| object.id).collect(),
            commits: order
                .iter()
                .filter(|object| object.kind == Kind::Commit)
                .map(|object| object.id)
                .collect(),
        })
    }

    /// Asks about every marked object the walk ended at, before anything is
    /// sent. A mark found wrong later is met by `UpdateRefs`, but by then a
    /// quota may be full of what the missing object keeps from being staged,
    /// and nothing could send it.
    async fn check_marks(&self, marked: &[ObjectId]) -> Result<(), SyncError> {
        let states = self.repository.check_objects(marked).await?;
        let missing: Vec<ObjectId> = marked
            .iter()
            .zip(states)
            .filter(|(_, state)| *state != ObjectState::Complete)
            .map(|(&id, _)| id)
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        Err(SyncError::ObjectsMissing {
            missing_count: missing.len() as u64,
            missing,
            invalid: Vec::new(),
        })
    }

    /// Sends what the store does not have of `order`, staging when a quota is
    /// full.
    async fn upload(&mut self, order: &[Reached]) -> Result<(), PushError> {
        let ids: Vec<ObjectId> = order.iter().map(|object| object.id).collect();
        // Every object is asked about before any is sent: the answer extends
        // each one's retention, and a commit already complete can be staged.
        let states = self.repository.check_objects(&ids).await?;
        let mut pending = Pending::default();
        let mut todo = Vec::new();
        for (index, (object, state)) in order.iter().zip(states).enumerate() {
            if state != ObjectState::Complete {
                todo.push(index);
            } else if object.kind == Kind::Commit {
                pending.add(self.cache, object)?;
            }
        }
        let limits = self.repository.limits();
        let (mut sent, mut covered) = (0, 0);
        while sent < todo.len() {
            let end = batch_end(order, &todo, sent, limits);
            let batch = todo[sent..end]
                .iter()
                .map(|&index| {
                    let object = &order[index];
                    read(self.cache, object.id, object.referrer).map(|bytes| bytes.to_vec())
                })
                .collect::<Result<Vec<_>, _>>()?;
            match self.repository.put_objects(&batch).await {
                Ok(_) => {
                    self.recreated.clear();
                    sent = end;
                    // Everything before the next object to send is stored.
                    let stored = todo.get(sent).copied().unwrap_or(order.len());
                    for object in &order[covered..stored] {
                        if object.kind == Kind::Commit {
                            pending.add(self.cache, object)?;
                        }
                    }
                    covered = stored;
                }
                Err(SyncError::UnanchoredQuota { limit }) => {
                    if !self.stage(&mut pending).await? {
                        return Err(over_quota(order, todo[sent], limit));
                    }
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    /// Anchors what has been uploaded: each head moves the staging bookmark
    /// of its line, or starts one. `false` when nothing was left to stage.
    async fn stage(&mut self, pending: &mut Pending) -> Result<bool, PushError> {
        let (_, lines) = self.list().await?;
        let expired: Vec<(PushId, ObjectId)> = self
            .lines
            .iter()
            .filter(|(id, _)| !lines.contains_key(id))
            .map(|(&id, &at)| (id, at))
            .collect();
        self.keep(lines);
        for &(id, at) in &expired {
            if !self.recreated.insert(id) {
                return Err(SyncError::NoProgress(
                    "a staging bookmark was gone again before anything more was uploaded"
                        .to_owned(),
                )
                .into());
            }
            self.spare.retain(|spare| *spare != id);
            self.move_line(id, None, at).await?;
        }
        let mut heads = pending.heads();
        heads.retain(|head| !self.lines.values().any(|at| at == head));
        let progressed = !expired.is_empty() || !heads.is_empty();
        let held: HashSet<ObjectId> = self.lines.values().copied().collect();
        let below = pending.below(&heads, &held);
        for (head, below) in heads.into_iter().zip(below) {
            // The nearest line that no earlier head has moved.
            let line = below
                .iter()
                .find_map(|at| self.lines.iter().find(|(_, line)| *line == at))
                .map(|(&id, &at)| (id, at));
            match line {
                Some((id, at)) => self.move_line(id, Some(at), head).await?,
                None => self.new_line(head).await?,
            }
        }
        pending.staged();
        Ok(progressed)
    }

    async fn move_line(
        &mut self,
        id: PushId,
        from: Option<ObjectId>,
        to: ObjectId,
    ) -> Result<(), PushError> {
        self.host.staging_under(id).map_err(PushError::Host)?;
        self.update(&[id.update(from, Some(to))])
            .await
            .map_err(of_staging)?;
        self.set_line(id, to);
        Ok(())
    }

    /// Creates a staging bookmark at `head`, its id saved first.
    async fn new_line(&mut self, head: ObjectId) -> Result<(), PushError> {
        for _ in 0..NAME_ATTEMPTS {
            let (id, saved_before) = if let Some(id) = self.spare.pop() {
                self.host.staging_under(id).map_err(PushError::Host)?;
                (id, true)
            } else {
                let id = self.host.new_staging_id();
                self.host.save_staging_id(id).map_err(PushError::Host)?;
                (id, false)
            };
            match self.update(&[id.update(None, Some(head))]).await {
                // With no operation the bookmark was at `head` already: an
                // earlier create of this id, whose answer never came.
                Ok(_) => {
                    self.set_line(id, head);
                    return Ok(());
                }
                // An earlier create of this id has landed since the bookmarks
                // were listed: it is a line like any other.
                Err(SyncError::RefMoved { .. }) if saved_before => {
                    self.spare.push(id);
                    let (_, lines) = self.list().await?;
                    self.keep(lines);
                }
                // Somebody else's bookmark has the name: it is left alone.
                Err(SyncError::RefMoved { .. }) => self
                    .host
                    .forget_staging_ids(&[id])
                    .map_err(PushError::Host)?,
                Err(error) => {
                    self.spare.push(id);
                    return Err(error.into());
                }
            }
        }
        Err(PushError::NoStagingName)
    }

    /// The one call that moves the ref and deletes every staging bookmark.
    async fn finish(&mut self) -> Result<u64, PushError> {
        let mut raced = false;
        loop {
            let from = if self.holds {
                Some(self.push.new)
            } else {
                self.push.expected
            };
            let mut updates = vec![update(self.push.key.clone(), from, Some(self.push.new))];
            updates.extend(self.lines.iter().map(|(id, &at)| id.update(Some(at), None)));
            // With more lines than one call takes, the rest go once the ref
            // has moved.
            let rest = updates.split_off(updates.len().min(MAX_REF_UPDATES));
            match self.update(&updates).await {
                Ok(answer) => {
                    for more in rest.chunks(MAX_REF_UPDATES) {
                        self.update(more).await.map_err(of_staging)?;
                    }
                    let ids: Vec<PushId> = self.seen.difference(&self.unproven).copied().collect();
                    self.host
                        .forget_staging_ids(&ids)
                        .map_err(PushError::Host)?;
                    return Ok(answer.epoch);
                }
                // A staging bookmark may have gone, or the ref may have moved.
                Err(SyncError::RefMoved { .. }) if !raced => {
                    raced = true;
                    self.read_refs().await?;
                }
                // Refused again. The ref is read first: if it is where it was,
                // the refusal was for a staging bookmark.
                Err(error @ SyncError::RefMoved { .. }) if !self.lines.is_empty() => {
                    self.read_refs().await?;
                    return Err(of_staging(error));
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
}

/// A failure of a call whose refusal can only be about a staging bookmark.
fn of_staging(error: SyncError) -> PushError {
    match error {
        SyncError::RefMoved { moved } => PushError::StagingMoved { moved },
        error => error.into(),
    }
}

impl Repository {
    /// Sends the objects `push.new` reaches from `cache` and moves the ref to
    /// it, in one call that also deletes the staging bookmarks.
    ///
    /// Objects marked `on_store` are not sent. The store is asked about the
    /// ones next to what is, and when it lacks one of those, or the ref is
    /// refused for a missing object, [`PushHost::clear_marks`] is called and
    /// everything is walked and sent once more.
    ///
    /// An unanchored-object quota is met by staging: a `reef/push/` bookmark
    /// for each line of history anchors what has been uploaded so far.
    ///
    /// Run again after any failure, a push resumes.
    ///
    /// The walk of the cache, the check that the move is forward and the reads
    /// of objects are synchronous, and on a large history the first two run
    /// for seconds. Give the push a thread of its own, as `spawn_blocking`
    /// with `Handle::block_on` does, and not a worker that other tasks share.
    pub async fn push(
        &self,
        cache: &ObjectCache,
        host: &dyn PushHost,
        push: &Push,
    ) -> Result<Pushed, PushError> {
        if let RefKey::Bookmark(name) = &push.key
            && name.starts_with(STAGING_PREFIX)
        {
            return Err(PushError::ReservedName(name.clone()));
        }
        if push.new == ObjectId::ROOT_COMMIT {
            return Err(PushError::RootCommit);
        }
        let mut run = Run {
            repository: self,
            cache,
            host,
            push,
            holds: false,
            lines: BTreeMap::new(),
            spare: host.staging_ids().map_err(PushError::Host)?,
            seen: HashSet::new(),
            unproven: HashSet::new(),
            recreated: HashSet::new(),
        };
        run.read_refs().await?;
        run.unproven = run.spare.iter().copied().collect();
        if !run.holds && !push.force {
            may_move(cache, push.expected, push.new)?;
        }
        let mut marks = Marks::Trust;
        loop {
            match run.attempt(marks).await {
                Err(PushError::Store(SyncError::ObjectsMissing {
                    missing,
                    invalid,
                    missing_count,
                })) => {
                    if marks == Marks::Ignore || !invalid.is_empty() {
                        return Err(PushError::ObjectsMissing {
                            missing,
                            invalid,
                            missing_count,
                        });
                    }
                    host.clear_marks().map_err(PushError::Host)?;
                    marks = Marks::Ignore;
                }
                outcome => return outcome,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lines_below_a_commit_are_listed_nearest_first() {
        let id = |n: u8| ObjectId::of(&[n]);
        let [a, b, c1, c2, c3, d, merge, both] = [1, 2, 3, 4, 5, 6, 7, 8].map(id);
        let mut pending = Pending::default();
        for (commit, parents) in [
            (c1, vec![a]),
            (c2, vec![c1]),
            (c3, vec![c2]),
            (d, vec![b]),
            (merge, vec![c3, d]),
            (both, vec![b, a]),
        ] {
            pending.parents.insert(commit, parents);
            pending.order.push(commit);
        }

        assert_eq!(
            pending.below(&[c3, merge, both], &HashSet::from([a, b])),
            [vec![a], vec![b, a], vec![b, a]],
            "fewest steps, then the earlier parent"
        );
        assert_eq!(
            pending.below(&[c3], &HashSet::from([a, c1])),
            [vec![c1, a]],
            "the search goes on past a line, for when another head has it"
        );
    }
}
