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

use std::collections::{BTreeMap, HashSet, VecDeque};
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
    fn staging_ids(&self) -> Result<Vec<PushId>, BoxError>;

    /// Saves `id`, durably: the bookmark it names is created next, and a
    /// crash must leave no bookmark that nothing names.
    fn save_staging_id(&self, id: PushId) -> Result<(), BoxError>;

    /// The store has no bookmark of this push's under these ids any more.
    fn forget_staging_ids(&self, ids: &[PushId]) -> Result<(), BoxError>;

    /// Clears the cache's `on_store` marks, under the lock that covers the
    /// caller's marking: the store lacks an object a mark said it held. The
    /// objects are walked again, marks ignored, only after this returns.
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
    /// may mark them `on_store`, if it is still at `epoch`, under the lock
    /// that covers its clearing.
    pub reached: Vec<ObjectId>,
}

/// Why a push failed. The ref may have moved all the same, when the answer
/// was lost or saving the caller's state failed afterwards; running the same
/// push again is safe, and finishes it.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PushError {
    /// The bookmark is one a push stages under.
    #[error("{0:?} is under reef/push/, which a push uses to stage objects")]
    ReservedName(String),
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
    /// A quota is full and no uploaded commit is left to stage: one commit
    /// brings more than the quota holds.
    #[error(
        "the store's {limit} quota is full and nothing is left to stage: commit {} brings {objects} objects of {bytes} bytes; raise the repository's quota with `reef-store quota set`",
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
            PushError::ReservedName(_) | PushError::NotACommit(_) => ErrorKind::InvalidArgument,
            PushError::NotFastForward { .. }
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
    if let Some(old) = cache.get(&expected)? {
        let tip = read(cache, new, None)?;
        if commit(expected, &old)?.change_id == commit(new, &tip)?.change_id {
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
    Err(PushError::NotFastForward { expected, new })
}

/// The commits on the store that this run has not staged.
#[derive(Default)]
struct Pending {
    /// Every commit ever added, so that each is staged once.
    seen: HashSet<ObjectId>,
    /// Those not staged since, with their parents.
    parents: BTreeMap<ObjectId, Vec<ObjectId>>,
}

impl Pending {
    fn add(&mut self, cache: &ObjectCache, object: &Reached) -> Result<(), PushError> {
        if self.seen.insert(object.id) {
            let encoding = read(cache, object.id, object.referrer)?;
            let parents = commit(object.id, &encoding)?.parents;
            self.parents.insert(object.id, parents);
        }
        Ok(())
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

    /// A line whose bookmark `head` descends from, so that moving it to
    /// `head` is a fast-forward.
    fn line_below(
        &self,
        head: ObjectId,
        lines: &BTreeMap<PushId, ObjectId>,
    ) -> Option<(PushId, ObjectId)> {
        let mut queue = VecDeque::from([head]);
        let mut seen = HashSet::new();
        while let Some(commit) = queue.pop_front() {
            for parent in self.parents.get(&commit)? {
                if let Some((&id, &at)) = lines.iter().find(|(_, at)| *at == parent) {
                    return Some((id, at));
                }
                if self.parents.contains_key(parent) && seen.insert(*parent) {
                    queue.push_back(*parent);
                }
            }
        }
        None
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
        self.lines = lines;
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
        })
    }

    /// Asks about every marked object the walk ended at, before anything is
    /// sent. A mark found wrong later is met by `UpdateRefs`, but by then a
    /// quota may be full of what the missing object keeps from being staged,
    /// and nothing could send it.
    async fn check_marks(&self, marked: &[ObjectId]) -> Result<(), SyncError> {
        let mut missing = Vec::new();
        for ids in marked.chunks(self.repository.limits().max_batch_entries) {
            let states = self.repository.check_objects(ids).await?;
            let lacked = ids
                .iter()
                .zip(states)
                .filter(|(_, state)| *state != ObjectState::Complete);
            missing.extend(lacked.map(|(&id, _)| id));
        }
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
            self.spare.retain(|spare| *spare != id);
            self.move_line(id, None, at).await?;
        }
        let mut heads = pending.heads();
        heads.retain(|head| !self.lines.values().any(|at| at == head));
        let progressed = !expired.is_empty() || !heads.is_empty();
        for head in heads {
            match pending.line_below(head, &self.lines) {
                Some((id, at)) => self.move_line(id, Some(at), head).await?,
                None => self.new_line(head).await?,
            }
        }
        pending.parents.clear();
        Ok(progressed)
    }

    async fn move_line(
        &mut self,
        id: PushId,
        from: Option<ObjectId>,
        to: ObjectId,
    ) -> Result<(), PushError> {
        self.update(&[id.update(from, Some(to))]).await?;
        self.lines.insert(id, to);
        Ok(())
    }

    /// Creates a staging bookmark at `head`, its id saved first.
    async fn new_line(&mut self, head: ObjectId) -> Result<(), PushError> {
        for _ in 0..NAME_ATTEMPTS {
            let id = if let Some(id) = self.spare.pop() {
                id
            } else {
                let id = self.host.new_staging_id();
                self.host.save_staging_id(id).map_err(PushError::Host)?;
                id
            };
            match self.update(&[id.update(None, Some(head))]).await {
                Ok(Updated {
                    operation: Some(_), ..
                }) => {
                    self.lines.insert(id, head);
                    return Ok(());
                }
                // Somebody else's bookmark has the name: it is left alone.
                Ok(_) | Err(SyncError::RefMoved { .. }) => self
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
                        self.update(more).await?;
                    }
                    let ids: Vec<PushId> = self.lines.keys().chain(&self.spare).copied().collect();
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
                Err(error) => return Err(error.into()),
            }
        }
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
        let mut run = Run {
            repository: self,
            cache,
            host,
            push,
            holds: false,
            lines: BTreeMap::new(),
            spare: host.staging_ids().map_err(PushError::Host)?,
        };
        run.read_refs().await?;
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
