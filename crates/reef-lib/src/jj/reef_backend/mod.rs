//! `ReefBackend`: jj-lib's `Backend` over Reef's object format and local cache
//! (ADR 0128 decisions 6 and 7).
//!
//! Reads run on any executor: they use no task-local state and no tokio handle.
//! A local miss asks the `ObjectSource` when one is configured, and otherwise is
//! `ObjectNotFound`.

pub(super) mod convert;

pub(crate) use convert::{jj_commit_to_encoding, person_from_jj, reef_commit_to_jj};

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::future::Future;
use std::io::{self, Write as _};
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::SystemTime;

use async_trait::async_trait;
use futures::AsyncRead;
use futures::AsyncReadExt as _;
use futures::future::BoxFuture;
use futures::io::Cursor;
use futures::stream::{self, BoxStream, StreamExt as _};
use jj_lib::backend::{
    Backend, BackendError, BackendInitError, BackendLoadError, BackendResult, ChangeId, Commit,
    CommitId, CopyHistory, CopyId, CopyRecord, FileId, RelatedCopy, SecureSig, SigningFn,
    SymlinkId, Tree, TreeId, TreeValue,
};
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::{RepoPath, RepoPathBuf};
use reef_objects::git::GitHash;
use reef_objects::id::ObjectId;
use reef_objects::{CHUNK_MAX, Entry, EntryValue, FileWriter, MAX_OBJECT, Object, decode};
use reef_pack::{Closure, ObjectCache, ObjectSink, ObjectSource, Want};

use super::git_export::GateMemory;

/// The most concurrent requests a backend with a remote source sends.
const SOURCE_CONCURRENCY: usize = 64;

/// The largest symlink target a Reef symlink object may hold (ADR 0128 decision 2).
const MAX_SYMLINK: usize = 65_535;

/// The jj-lib backend over Reef's object format and local object cache (ADR 0128
/// decisions 6 and 7).
#[derive(Debug)]
pub struct ReefBackend {
    store: Arc<StoreAccess>,
    root_commit_id: CommitId,
    root_change_id: ChangeId,
    empty_tree_id: TreeId,
    /// The git hash of this repository's git ids, as its store records it (R4.16).
    git_hash: GitHash,
    /// What the landing gate worked out this run.
    gate: GateMemory,
}

/// The file in the store that records [`ReefBackend::git_hash`].
const GIT_HASH: &str = "git-hash";

/// What every read and write needs: the cache, an optional source and the
/// semaphore bounding source requests.
struct StoreAccess {
    cache: Arc<ObjectCache>,
    source: Option<Arc<dyn ObjectSource>>,
    permits: Arc<Semaphore>,
}

impl fmt::Debug for StoreAccess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoreAccess")
            .field("cache", &"ObjectCache")
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

/// A small executor-independent counting semaphore for source requests.
#[derive(Debug)]
struct Semaphore {
    state: Mutex<SemaphoreState>,
}

#[derive(Debug)]
struct SemaphoreState {
    available: usize,
    next_id: u64,
    /// One waker per waiting `AcquirePermit`, keyed by its id. A release wakes
    /// every waiter, and a permit removes its entry on poll or cancel, so a
    /// cancelled or twice-polled waiter cannot consume another waiter's wakeup.
    waiters: VecDeque<(u64, Waker)>,
}

impl Semaphore {
    fn new(permits: usize) -> Self {
        Self {
            state: Mutex::new(SemaphoreState {
                available: permits,
                next_id: 0,
                waiters: VecDeque::new(),
            }),
        }
    }

    fn acquire(self: &Arc<Self>) -> AcquirePermit {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.next_id = state.next_id.wrapping_add(1);
        AcquirePermit {
            semaphore: Arc::clone(self),
            id: state.next_id,
        }
    }

    fn release(&self) {
        let waiters: Vec<Waker> = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.available = state.available.saturating_add(1);
            state.waiters.drain(..).map(|(_, waker)| waker).collect()
        };
        for waker in waiters {
            waker.wake();
        }
    }
}

struct AcquirePermit {
    semaphore: Arc<Semaphore>,
    id: u64,
}

impl fmt::Debug for AcquirePermit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AcquirePermit")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl Future for AcquirePermit {
    type Output = SemaphorePermit;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = self
            .semaphore
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if state.available > 0 {
            state.available -= 1;
            state.waiters.retain(|(id, _)| *id != self.id);
            drop(state);
            Poll::Ready(SemaphorePermit {
                semaphore: Arc::clone(&self.semaphore),
            })
        } else {
            state.waiters.retain(|(id, _)| *id != self.id);
            state.waiters.push_back((self.id, cx.waker().clone()));
            Poll::Pending
        }
    }
}

impl Drop for AcquirePermit {
    fn drop(&mut self) {
        let mut state = self
            .semaphore
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.waiters.retain(|(id, _)| *id != self.id);
    }
}

#[derive(Debug)]
struct SemaphorePermit {
    semaphore: Arc<Semaphore>,
}

impl Drop for SemaphorePermit {
    fn drop(&mut self) {
        self.semaphore.release();
    }
}

fn not_found(object_type: &str, hash: String) -> BackendError {
    BackendError::ObjectNotFound {
        object_type: object_type.to_owned(),
        hash,
        source: None,
    }
}

fn read_error(
    object_type: &str,
    hash: String,
    source: impl std::error::Error + Send + Sync + 'static,
) -> BackendError {
    BackendError::ReadObject {
        object_type: object_type.to_owned(),
        hash,
        source: Box::new(source),
    }
}

fn write_error(
    object_type: &'static str,
    source: impl std::error::Error + Send + Sync + 'static,
) -> BackendError {
    BackendError::WriteObject {
        object_type,
        source: Box::new(source),
    }
}

/// An object of the wrong kind: `tree_presence` tells this from a corrupt
/// read by its classification, which must not be an `io::Error`'s `Io`.
#[derive(Debug, thiserror::Error)]
#[error("the object is not a {0}")]
struct WrongKind(&'static str);

fn wrong_kind(id: &ObjectId, expected: &'static str) -> BackendError {
    read_error(expected, id.hex(), WrongKind(expected))
}

fn check_tree_entry_name(name: &str, previous: Option<&[u8]>) -> BackendResult<()> {
    let bytes = name.as_bytes();
    if name.is_empty() || name == "." || name == ".." || bytes.contains(&b'/') || bytes.contains(&0)
    {
        return Err(write_error(
            "tree",
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("tree entry name {name:?} is not allowed"),
            ),
        ));
    }
    if let Some(previous) = previous
        && previous >= bytes
    {
        return Err(write_error(
            "tree",
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("tree entries are not strictly ascending at {name:?}"),
            ),
        ));
    }
    Ok(())
}

pub(crate) fn encoded_tree_len(entries: &[Entry<'_>]) -> usize {
    let mut encoded_len = 1 + convert::uvarint_len(entries.len() as u64);
    for entry in entries {
        let mut entry_len = convert::lbytes_len(entry.name.len()) + 1;
        match &entry.value {
            EntryValue::File { size, .. } => {
                entry_len += reef_objects::id::ID_LEN + convert::uvarint_len(*size);
            }
            EntryValue::Symlink(_) | EntryValue::Tree(_) => {
                entry_len += reef_objects::id::ID_LEN;
            }
            EntryValue::GitSubmodule(id) => {
                entry_len += convert::lbytes_len(id.len());
            }
        }
        encoded_len += entry_len;
    }
    encoded_len
}

/// Fetches `id` through the source into the cache, holding one permit and
/// flushing at the end of the fetch. `object_type` names the object only in
/// errors.
fn fetch_object(
    store: Arc<StoreAccess>,
    id: ObjectId,
    object_type: &'static str,
) -> BoxFuture<'static, Result<(), BackendError>> {
    Box::pin(async move {
        let Some(source) = store.source.clone() else {
            return Err(not_found(object_type, id.hex()));
        };
        let _permit = store.permits.acquire().await;
        let want = Want {
            ids: vec![id],
            closure: Closure::Exact,
            path_prefixes: Vec::new(),
            have: Vec::new(),
        };
        let sink: &dyn ObjectSink = store.cache.as_ref();
        let fetched = source.fetch(want, sink).await;
        let flushed = store.cache.flush();
        fetched.map_err(|error| read_error(object_type, id.hex(), error))?;
        flushed.map_err(|error| read_error(object_type, id.hex(), error))?;
        Ok(())
    })
}

/// Reads `id`, first from the cache and then through the source.
async fn load_object(
    store: &Arc<StoreAccess>,
    id: ObjectId,
    object_type: &'static str,
) -> BackendResult<Arc<[u8]>> {
    if let Some(bytes) = store
        .cache
        .get(&id)
        .map_err(|error| read_error(object_type, id.hex(), error))?
    {
        return Ok(bytes);
    }
    if store.source.is_some() {
        fetch_object(Arc::clone(store), id, object_type).await?;
        if let Some(bytes) = store
            .cache
            .get(&id)
            .map_err(|error| read_error(object_type, id.hex(), error))?
        {
            return Ok(bytes);
        }
    }
    Err(not_found(object_type, id.hex()))
}

/// Writes `git_hash` to the store directory `dir`, unless it records it already. It is
/// written once: another hash there is an error.
pub(super) fn write_git_hash(dir: &Path, git_hash: GitHash) -> io::Result<()> {
    let path = dir.join(GIT_HASH);
    match read_git_hash(dir) {
        Ok(found) if found == git_hash => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} already records another git hash", path.display()),
            ));
        }
        Err(error) => return Err(error),
    }
    let temporary = dir.join("git-hash.tmp");
    let mut file = std::fs::File::create(&temporary)?;
    file.write_all(match git_hash {
        GitHash::Sha1 => b"sha1\n",
        GitHash::Sha256 => b"sha256\n",
    })?;
    file.sync_all()?;
    std::fs::rename(&temporary, &path)?;
    std::fs::File::open(dir)?.sync_all()
}

/// The git hash the store directory `dir` records.
fn read_git_hash(dir: &Path) -> io::Result<GitHash> {
    let path = dir.join(GIT_HASH);
    let missing = |kind, why: &str| {
        let path = path.display();
        io::Error::new(
            kind,
            format!("{path} {why}: it says whether this repository's git ids are SHA-1 or SHA-256"),
        )
    };
    match std::fs::read(&path) {
        Ok(text) if text == b"sha1\n" => Ok(GitHash::Sha1),
        Ok(text) if text == b"sha256\n" => Ok(GitHash::Sha256),
        Ok(_) => Err(missing(
            io::ErrorKind::InvalidData,
            "says neither sha1 nor sha256",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Err(missing(error.kind(), "is missing"))
        }
        Err(error) => Err(error),
    }
}

impl ReefBackend {
    /// The backend's name in `.jj/repo/store/type`.
    pub const NAME: &'static str = "reef";

    /// Creates a Reef store under `store_path` (the `.jj/repo/store` directory), in its
    /// `reef/` subdirectory (ADR 0128 decision 8). `git_hash` is the hash of the
    /// repository's git ids for good: that of the git repository it is migrated from, SHA-1
    /// for one made without git history.
    pub fn init(
        store_path: &Path,
        source: Option<Arc<dyn ObjectSource>>,
        git_hash: GitHash,
    ) -> Result<Self, BackendInitError> {
        let dir = store_path.join("reef");
        let cache = ObjectCache::init(&dir).map_err(BackendInitError::new)?;
        write_git_hash(&dir, git_hash).map_err(BackendInitError::new)?;
        Ok(Self::with_cache(Arc::new(cache), source, git_hash))
    }

    /// Opens the Reef store under `store_path` (the `.jj/repo/store` directory), recovering any
    /// pack whose writer died.
    pub fn load(
        store_path: &Path,
        source: Option<Arc<dyn ObjectSource>>,
    ) -> Result<Self, BackendLoadError> {
        let dir = store_path.join("reef");
        let cache = ObjectCache::open(&dir).map_err(BackendLoadError::new)?;
        let git_hash = read_git_hash(&dir).map_err(BackendLoadError::new)?;
        Ok(Self::with_cache(Arc::new(cache), source, git_hash))
    }

    /// [`ReefBackend::load`] of a store no other process has open, whose index is then not
    /// mapped: migration's staging store.
    pub(crate) fn load_unshared(store_path: &Path) -> Result<Self, BackendLoadError> {
        let dir = store_path.join("reef");
        let cache = ObjectCache::open_unshared(&dir).map_err(BackendLoadError::new)?;
        let git_hash = read_git_hash(&dir).map_err(BackendLoadError::new)?;
        Ok(Self::with_cache(Arc::new(cache), None, git_hash))
    }

    fn with_cache(
        cache: Arc<ObjectCache>,
        source: Option<Arc<dyn ObjectSource>>,
        git_hash: GitHash,
    ) -> Self {
        Self {
            store: Arc::new(StoreAccess {
                cache,
                source,
                permits: Arc::new(Semaphore::new(SOURCE_CONCURRENCY)),
            }),
            root_commit_id: CommitId::from_bytes(&[0; 32]),
            root_change_id: ChangeId::from_bytes(&[0; 16]),
            empty_tree_id: TreeId::from_bytes(ObjectId::EMPTY_TREE.as_bytes()),
            git_hash,
            gate: GateMemory::default(),
        }
    }

    /// The hash of this repository's git ids, SHA-1 or SHA-256, set when its store was made.
    pub fn git_hash(&self) -> GitHash {
        self.git_hash
    }

    pub(super) fn gate(&self) -> &GateMemory {
        &self.gate
    }

    /// This backend's local object cache.
    pub fn cache(&self) -> &Arc<ObjectCache> {
        &self.store.cache
    }

    pub(crate) async fn object(
        &self,
        id: ObjectId,
        object_type: &'static str,
    ) -> BackendResult<Arc<[u8]>> {
        load_object(&self.store, id, object_type).await
    }

    /// The git mode of each entry of tree `id` that is not its type's usual
    /// spelling, by name (ADR 0128 decision 2). jj's `TreeValue` holds none,
    /// so this reads the Reef tree itself.
    pub(crate) async fn git_modes(&self, id: &TreeId) -> BackendResult<BTreeMap<String, String>> {
        if id == &self.empty_tree_id {
            return Ok(BTreeMap::new());
        }
        let object_id = convert::tree_id(id)?;
        let bytes = self.object(object_id, "tree").await?;
        match decode(&bytes).map_err(|error| read_error("tree", id.hex(), error))? {
            Object::Tree(tree) => Ok(tree
                .entries
                .iter()
                .filter_map(|entry| {
                    let mode = String::from_utf8_lossy(entry.git_mode?.as_bytes());
                    Some((entry.name.to_owned(), mode.into_owned()))
                })
                .collect()),
            _ => Err(wrong_kind(&object_id, "tree")),
        }
    }

    /// Records a file's content length from its content when the row is absent
    /// or disagrees, logging the disagreement (ADR 0128 decision 8).
    fn note_file_size(&self, id: ObjectId, len: u64) -> BackendResult<()> {
        let recorded = self
            .store
            .cache
            .file_size(&id)
            .map_err(|error| read_error("file", id.hex(), error))?;
        match recorded {
            Some(size) if size == len => Ok(()),
            Some(size) => {
                tracing::warn!(
                    "the file_sizes row for {} differs from the file's content length: recorded {size}, actual {len}",
                    id.hex()
                );
                self.store
                    .cache
                    .set_file_size(&id, len)
                    .map_err(|error| read_error("file", id.hex(), error))
            }
            None => self
                .store
                .cache
                .set_file_size(&id, len)
                .map_err(|error| read_error("file", id.hex(), error)),
        }
    }

    /// A file's content length: from `file_sizes`, else from its root object.
    pub(crate) async fn file_size_for(&self, id: &FileId) -> BackendResult<u64> {
        let object_id = convert::file_id(id)?;
        if let Some(size) = self
            .store
            .cache
            .file_size(&object_id)
            .map_err(|error| read_error("file", id.hex(), error))?
        {
            return Ok(size);
        }
        let bytes = self.object(object_id, "file").await?;
        match decode(&bytes).map_err(|error| read_error("file", id.hex(), error))? {
            Object::Blob(content) => Ok(content.len() as u64),
            Object::ChunkList(list) => Ok(list.total_size),
            _ => Err(wrong_kind(&object_id, "file")),
        }
    }

    /// The files under `tree_id` at `prefix`, for exact rename detection.
    async fn collect_files(
        &self,
        prefix: &str,
        tree_id: TreeId,
        out: &mut Vec<(String, FileId)>,
    ) -> BackendResult<()> {
        let mut stack = vec![(prefix.to_owned(), tree_id)];
        while let Some((prefix, tree_id)) = stack.pop() {
            let tree = Backend::read_tree(self, RepoPath::root(), &tree_id).await?;
            for entry in tree.entries() {
                let path = join_path(&prefix, entry.name().as_internal_str());
                match entry.value() {
                    TreeValue::File { id, .. } => out.push((path, id.clone())),
                    TreeValue::Tree(id) => stack.push((path, id.clone())),
                    TreeValue::Symlink(_) | TreeValue::GitSubmodule(_) => {}
                }
            }
        }
        Ok(())
    }

    /// Walks two trees together, skipping equal subtrees, and gathers files
    /// present only on each side, descending into one-sided subtrees.
    async fn diff_tree_files(
        &self,
        root_tree: TreeId,
        head_tree: TreeId,
        root_only: &mut Vec<(String, FileId)>,
        head_only: &mut Vec<(String, FileId)>,
    ) -> BackendResult<()> {
        let mut stack = vec![(String::new(), root_tree, head_tree)];
        while let Some((prefix, root_id, head_id)) = stack.pop() {
            if root_id == head_id {
                continue;
            }
            let root_tree = Backend::read_tree(self, RepoPath::root(), &root_id).await?;
            let head_tree = Backend::read_tree(self, RepoPath::root(), &head_id).await?;
            let entries = |tree: &Tree| -> BTreeMap<String, TreeValue> {
                tree.entries()
                    .map(|entry| {
                        (
                            entry.name().as_internal_str().to_owned(),
                            entry.value().clone(),
                        )
                    })
                    .collect()
            };
            let root_entries = entries(&root_tree);
            let head_entries = entries(&head_tree);
            let mut names: BTreeSet<&str> = BTreeSet::new();
            names.extend(root_entries.keys().map(String::as_str));
            names.extend(head_entries.keys().map(String::as_str));
            for name in names {
                let path = join_path(&prefix, name);
                match (root_entries.get(name), head_entries.get(name)) {
                    (Some(TreeValue::Tree(root_sub)), Some(TreeValue::Tree(head_sub))) => {
                        if root_sub != head_sub {
                            stack.push((path, root_sub.clone(), head_sub.clone()));
                        }
                    }
                    (Some(TreeValue::Tree(root_sub)), Some(head_value)) => {
                        self.collect_files(&path, root_sub.clone(), root_only)
                            .await?;
                        if let TreeValue::File { id, .. } = head_value {
                            head_only.push((path, id.clone()));
                        }
                    }
                    (Some(root_value), Some(TreeValue::Tree(head_sub))) => {
                        self.collect_files(&path, head_sub.clone(), head_only)
                            .await?;
                        if let TreeValue::File { id, .. } = root_value {
                            root_only.push((path, id.clone()));
                        }
                    }
                    (Some(_), Some(_)) | (None, None) => {}
                    (None, Some(head_value)) => match head_value {
                        TreeValue::File { id, .. } => head_only.push((path, id.clone())),
                        TreeValue::Tree(id) => {
                            self.collect_files(&path, id.clone(), head_only).await?;
                        }
                        TreeValue::Symlink(_) | TreeValue::GitSubmodule(_) => {}
                    },
                    (Some(root_value), None) => match root_value {
                        TreeValue::File { id, .. } => root_only.push((path, id.clone())),
                        TreeValue::Tree(id) => {
                            self.collect_files(&path, id.clone(), root_only).await?;
                        }
                        TreeValue::Symlink(_) | TreeValue::GitSubmodule(_) => {}
                    },
                }
            }
        }
        Ok(())
    }

    /// Exact renames between the first root tree terms of `root` and `head`
    /// (ADR 0128 decision 7): a path only in `head` whose file id equals a path
    /// only in `root` is reported with the first such source path in byte order.
    async fn copy_records_between(
        &self,
        paths: Option<Vec<RepoPathBuf>>,
        root: &CommitId,
        head: &CommitId,
    ) -> BackendResult<Vec<CopyRecord>> {
        let root_commit = Backend::read_commit(self, root).await?;
        let head_commit = Backend::read_commit(self, head).await?;
        let root_tree = root_commit
            .root_tree
            .iter()
            .next()
            .cloned()
            .unwrap_or_else(|| self.empty_tree_id.clone());
        let head_tree = head_commit
            .root_tree
            .iter()
            .next()
            .cloned()
            .unwrap_or_else(|| self.empty_tree_id.clone());

        let mut root_only: Vec<(String, FileId)> = Vec::new();
        let mut head_only: Vec<(String, FileId)> = Vec::new();
        self.diff_tree_files(root_tree, head_tree, &mut root_only, &mut head_only)
            .await?;
        root_only.sort_by(|a, b| a.0.cmp(&b.0));
        head_only.sort_by(|a, b| a.0.cmp(&b.0));
        let mut sources: BTreeMap<Vec<u8>, String> = BTreeMap::new();
        for (path, id) in root_only {
            sources.entry(id.as_bytes().to_vec()).or_insert(path);
        }
        let mut records = Vec::new();
        for (target_path, id) in head_only {
            let Some(source_path) = sources.get(id.as_bytes()) else {
                continue;
            };
            let target = RepoPathBuf::from_internal_string(&target_path)
                .map_err(|error| read_error("commit", head.hex(), error))?;
            if paths
                .as_ref()
                .is_some_and(|filter| !filter.contains(&target))
            {
                continue;
            }
            let source = RepoPathBuf::from_internal_string(source_path)
                .map_err(|error| read_error("commit", root.hex(), error))?;
            records.push(CopyRecord {
                target,
                target_commit: head.clone(),
                source,
                source_file: id,
                source_commit: root.clone(),
            });
        }
        Ok(records)
    }
}

fn join_path(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_owned()
    } else {
        format!("{prefix}/{name}")
    }
}

fn system_time_ms(time: SystemTime) -> i64 {
    match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_millis()).unwrap_or(i64::MAX),
        Err(error) => {
            let millis = i64::try_from(error.duration().as_millis()).unwrap_or(i64::MAX);
            millis.saturating_neg()
        }
    }
}

/// One chunk list level being walked in order.
struct Frame {
    children: Vec<(ObjectId, u64)>,
    index: usize,
    level: u8,
}

/// The child a pending source fetch is for.
struct PendingChild {
    id: ObjectId,
    size: u64,
    parent_level: u8,
    is_last: bool,
}

/// A reader over a chunk list that walks its children in order and fetches
/// missing children through the source level by level (ADR 0128 decision 7).
struct ChunkListReader {
    store: Arc<StoreAccess>,
    frames: Vec<Frame>,
    blob: Option<Vec<u8>>,
    pos: usize,
    pending: Option<BoxFuture<'static, Result<(), BackendError>>>,
    pending_child: Option<PendingChild>,
}

impl ChunkListReader {
    fn new(store: Arc<StoreAccess>, children: Vec<(ObjectId, u64)>, level: u8) -> Self {
        Self {
            store,
            frames: vec![Frame {
                children,
                index: 0,
                level,
            }],
            blob: None,
            pos: 0,
            pending: None,
            pending_child: None,
        }
    }

    /// Accepts a child object's encoding, checking its kind, level and size
    /// against the parent's entry.
    fn accept_bytes(&mut self, bytes: &[u8], child: &PendingChild) -> BackendResult<()> {
        let hash = child.id.hex();
        match decode(bytes).map_err(|error| read_error("file", hash.clone(), error))? {
            Object::Blob(content) => {
                if content.len() as u64 != child.size {
                    return Err(read_error(
                        "file",
                        hash,
                        io::Error::other("a chunk's length does not match its entry"),
                    ));
                }
                if child.parent_level != 0 && !child.is_last {
                    return Err(read_error(
                        "file",
                        hash,
                        io::Error::other("a non-last chunk of a list above level 0 is not a blob"),
                    ));
                }
                self.blob = Some(content.to_vec());
                self.pos = 0;
                Ok(())
            }
            Object::ChunkList(list) => {
                let valid_level = child.parent_level > 0
                    && list.level < child.parent_level
                    && (list.level + 1 == child.parent_level || child.is_last);
                if !valid_level {
                    return Err(read_error(
                        "file",
                        hash,
                        io::Error::other("a chunk list child has an invalid level"),
                    ));
                }
                if list.total_size != child.size {
                    return Err(read_error(
                        "file",
                        hash,
                        io::Error::other("a chunk list's size does not match its entry"),
                    ));
                }
                self.frames.push(Frame {
                    children: list.children,
                    index: 0,
                    level: list.level,
                });
                Ok(())
            }
            _ => Err(read_error(
                "file",
                hash,
                io::Error::other("a chunk's object is not a blob or chunk list"),
            )),
        }
    }
}

impl AsyncRead for ChunkListReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let this = self.get_mut();
        loop {
            if let Some(pending) = this.pending.as_mut() {
                match pending.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(result) => {
                        this.pending = None;
                        let Some(child) = this.pending_child.take() else {
                            return Poll::Ready(Err(io::Error::other(
                                "a pending fetch had no child",
                            )));
                        };
                        if let Err(error) = result {
                            return Poll::Ready(Err(io::Error::other(error)));
                        }
                        let bytes = match this.store.cache.get(&child.id) {
                            Ok(Some(bytes)) => bytes,
                            Ok(None) => {
                                return Poll::Ready(Err(io::Error::other(not_found(
                                    "file",
                                    child.id.hex(),
                                ))));
                            }
                            Err(error) => return Poll::Ready(Err(io::Error::other(error))),
                        };
                        if let Err(error) = this.accept_bytes(&bytes, &child) {
                            return Poll::Ready(Err(io::Error::other(error)));
                        }
                    }
                }
            }
            if let Some(blob) = this.blob.as_ref() {
                if this.pos < blob.len() {
                    let remaining = &blob[this.pos..];
                    let n = remaining.len().min(buf.len());
                    buf[..n].copy_from_slice(&remaining[..n]);
                    this.pos += n;
                    if this.pos == blob.len() {
                        this.blob = None;
                        this.pos = 0;
                    }
                    return Poll::Ready(Ok(n));
                }
                this.blob = None;
                this.pos = 0;
            }
            let Some(frame) = this.frames.last_mut() else {
                return Poll::Ready(Ok(0));
            };
            if frame.index >= frame.children.len() {
                this.frames.pop();
                continue;
            }
            let (child_id, child_size) = frame.children[frame.index];
            let parent_level = frame.level;
            let is_last = frame.index + 1 == frame.children.len();
            frame.index += 1;
            let child = PendingChild {
                id: child_id,
                size: child_size,
                parent_level,
                is_last,
            };
            match this.store.cache.get(&child_id) {
                Ok(Some(bytes)) => {
                    if let Err(error) = this.accept_bytes(&bytes, &child) {
                        return Poll::Ready(Err(io::Error::other(error)));
                    }
                }
                Ok(None) => {
                    if this.store.source.is_none() {
                        return Poll::Ready(Err(io::Error::other(not_found(
                            "file",
                            child_id.hex(),
                        ))));
                    }
                    this.pending = Some(fetch_object(Arc::clone(&this.store), child_id, "file"));
                    this.pending_child = Some(child);
                }
                Err(error) => return Poll::Ready(Err(io::Error::other(error))),
            }
        }
    }
}

#[async_trait]
impl Backend for ReefBackend {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn commit_id_length(&self) -> usize {
        reef_objects::id::ID_LEN
    }

    fn change_id_length(&self) -> usize {
        16
    }

    fn root_commit_id(&self) -> &CommitId {
        &self.root_commit_id
    }

    fn root_change_id(&self) -> &ChangeId {
        &self.root_change_id
    }

    fn empty_tree_id(&self) -> &TreeId {
        &self.empty_tree_id
    }

    fn concurrency(&self) -> usize {
        if self.store.source.is_some() {
            SOURCE_CONCURRENCY
        } else {
            1
        }
    }

    async fn read_file(
        &self,
        _path: &RepoPath,
        id: &FileId,
    ) -> BackendResult<Pin<Box<dyn AsyncRead + Send>>> {
        let object_id = convert::file_id(id)?;
        let bytes = self.object(object_id, "file").await?;
        let object = decode(&bytes).map_err(|error| read_error("file", id.hex(), error))?;
        match object {
            Object::Blob(content) => {
                self.note_file_size(object_id, content.len() as u64)?;
                Ok(Box::pin(Cursor::new(content.to_vec())))
            }
            Object::ChunkList(list) => {
                self.note_file_size(object_id, list.total_size)?;
                let reader =
                    ChunkListReader::new(Arc::clone(&self.store), list.children, list.level);
                Ok(Box::pin(reader))
            }
            _ => Err(wrong_kind(&object_id, "file")),
        }
    }

    async fn write_file(
        &self,
        _path: &RepoPath,
        contents: &mut (dyn AsyncRead + Send + Unpin),
    ) -> BackendResult<FileId> {
        let cache = Arc::clone(&self.store.cache);
        let mut writer = FileWriter::new(move |_id: ObjectId, encoding: &[u8]| {
            cache
                .insert_local(encoding, false)
                .map(|_| ())
                .map_err(|error| write_error("file", error))
        });
        let mut buffer = vec![0u8; CHUNK_MAX];
        loop {
            let read = contents
                .read(&mut buffer)
                .await
                .map_err(|error| write_error("file", error))?;
            if read == 0 {
                break;
            }
            writer.write(&buffer[..read])?;
        }
        let (id, _size) = writer.finish()?;
        Ok(FileId::new(id.as_bytes().to_vec()))
    }

    async fn read_symlink(&self, _path: &RepoPath, id: &SymlinkId) -> BackendResult<String> {
        let object_id = convert::symlink_id(id)?;
        let bytes = self.object(object_id, "symlink").await?;
        match decode(&bytes).map_err(|error| read_error("symlink", id.hex(), error))? {
            Object::Symlink(target) => {
                String::from_utf8(target.to_vec()).map_err(|error| BackendError::InvalidUtf8 {
                    object_type: "symlink".to_owned(),
                    hash: id.hex(),
                    source: error.utf8_error(),
                })
            }
            _ => Err(wrong_kind(&object_id, "symlink")),
        }
    }

    async fn write_symlink(&self, _path: &RepoPath, target: &str) -> BackendResult<SymlinkId> {
        if target.len() > MAX_SYMLINK {
            return Err(write_error(
                "symlink",
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "a symlink target exceeds 65,535 bytes",
                ),
            ));
        }
        let mut encoding = Vec::with_capacity(1 + target.len());
        Object::Symlink(target.as_bytes()).encode(&mut encoding);
        let id = self
            .store
            .cache
            .insert_local(&encoding, false)
            .map_err(|error| write_error("symlink", error))?;
        Ok(SymlinkId::new(id.as_bytes().to_vec()))
    }

    async fn read_copy(&self, _id: &CopyId) -> BackendResult<CopyHistory> {
        Err(BackendError::Unsupported(
            "the reef backend doesn't support tracked copies yet".to_owned(),
        ))
    }

    async fn write_copy(&self, _contents: &CopyHistory) -> BackendResult<CopyId> {
        Err(BackendError::Unsupported(
            "the reef backend doesn't support tracked copies yet".to_owned(),
        ))
    }

    async fn get_related_copies(&self, _copy_id: &CopyId) -> BackendResult<Vec<RelatedCopy>> {
        Err(BackendError::Unsupported(
            "the reef backend doesn't support tracked copies yet".to_owned(),
        ))
    }

    async fn read_tree(&self, _path: &RepoPath, id: &TreeId) -> BackendResult<Tree> {
        if id == &self.empty_tree_id {
            return Ok(Tree::default());
        }
        let object_id = convert::tree_id(id)?;
        let bytes = self.object(object_id, "tree").await?;
        match decode(&bytes).map_err(|error| read_error("tree", id.hex(), error))? {
            Object::Tree(tree) => convert::reef_tree_to_jj(&tree, &id.hex()),
            _ => Err(wrong_kind(&object_id, "tree")),
        }
    }

    async fn write_tree(&self, _path: &RepoPath, contents: &Tree) -> BackendResult<TreeId> {
        if contents.is_empty() {
            return Ok(self.empty_tree_id.clone());
        }
        let mut entries: Vec<Entry<'_>> = Vec::new();
        let mut previous_name: Option<&[u8]> = None;
        for entry in contents.entries() {
            let name = entry.name().as_internal_str();
            check_tree_entry_name(name, previous_name)?;
            previous_name = Some(name.as_bytes());
            let value = match entry.value() {
                TreeValue::File {
                    id,
                    executable,
                    copy_id,
                } => {
                    if *copy_id != CopyId::placeholder() {
                        return Err(BackendError::Unsupported(
                            "the reef backend doesn't support tracked copies yet".to_owned(),
                        ));
                    }
                    let object_id = convert::file_id(id)?;
                    let size = self.file_size_for(id).await?;
                    EntryValue::File {
                        id: object_id,
                        executable: *executable,
                        size,
                    }
                }
                TreeValue::Symlink(id) => EntryValue::Symlink(convert::symlink_id(id)?),
                TreeValue::Tree(id) => EntryValue::Tree(convert::tree_id(id)?),
                TreeValue::GitSubmodule(id) => {
                    let bytes = id.as_bytes();
                    if bytes.len() != 20 && bytes.len() != 32 {
                        return Err(write_error(
                            "tree",
                            io::Error::new(
                                io::ErrorKind::InvalidInput,
                                format!(
                                    "a git submodule id is {} bytes, not 20 or 32",
                                    bytes.len()
                                ),
                            ),
                        ));
                    }
                    EntryValue::GitSubmodule(bytes)
                }
            };
            entries.push(Entry {
                name,
                value,
                git_mode: None,
            });
        }
        let encoded_len = encoded_tree_len(&entries);
        if encoded_len > MAX_OBJECT {
            return Err(write_error(
                "tree",
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("the tree's encoding is {encoded_len} bytes, over the 16 MiB limit"),
                ),
            ));
        }
        let mut encoding = Vec::new();
        Object::Tree(reef_objects::Tree { entries }).encode(&mut encoding);
        let id = self
            .store
            .cache
            .insert_local(&encoding, false)
            .map_err(|error| write_error("tree", error))?;
        Ok(TreeId::new(id.as_bytes().to_vec()))
    }

    async fn read_commit(&self, id: &CommitId) -> BackendResult<Commit> {
        if id == &self.root_commit_id {
            return Ok(jj_lib::backend::make_root_commit(
                self.root_change_id.clone(),
                self.empty_tree_id.clone(),
            ));
        }
        let object_id = convert::commit_id(id)?;
        let bytes = self.object(object_id, "commit").await?;
        match decode(&bytes).map_err(|error| read_error("commit", id.hex(), error))? {
            Object::Commit(commit) => reef_commit_to_jj(&commit, &bytes)
                .map_err(|error| read_error("commit", id.hex(), error)),
            _ => Err(wrong_kind(&object_id, "commit")),
        }
    }

    #[allow(
        elided_lifetimes_in_paths,
        reason = "the trait method spells SigningFn with an elided lifetime"
    )]
    async fn write_commit(
        &self,
        mut contents: Commit,
        sign_with: Option<&mut SigningFn>,
    ) -> BackendResult<(CommitId, Commit)> {
        if contents.secure_sig.is_some() {
            return Err(BackendError::Other("commit.secure_sig was set".into()));
        }
        if contents.parents.is_empty() {
            return Err(BackendError::Other(
                "Cannot write a commit with no parents".into(),
            ));
        }
        let mut encoding = jj_commit_to_encoding(&contents, &[], &[])?;
        if let Some(sign) = sign_with {
            let prefix_len = reef_objects::Commit::signed_prefix_len(&encoding)
                .map_err(|error| write_error("commit", error))?;
            let prefix = encoding[..prefix_len].to_vec();
            let sig = sign(&prefix).map_err(|error| write_error("commit", error))?;
            encoding = jj_commit_to_encoding(&contents, &sig, &[])?;
            contents.secure_sig = Some(SecureSig { data: prefix, sig });
        }
        let id = self
            .store
            .cache
            .insert_local(&encoding, false)
            .map_err(|error| write_error("commit", error))?;
        self.store
            .cache
            .flush()
            .map_err(|error| write_error("commit", error))?;
        Ok((CommitId::new(id.as_bytes().to_vec()), contents))
    }

    fn get_copy_records(
        &self,
        paths: Option<&[RepoPathBuf]>,
        root_id: &CommitId,
        head_id: &CommitId,
    ) -> BackendResult<BoxStream<'_, BackendResult<CopyRecord>>> {
        let paths = paths.map(<[RepoPathBuf]>::to_vec);
        let root = root_id.clone();
        let head = head_id.clone();
        let future = async move {
            match self.copy_records_between(paths, &root, &head).await {
                Ok(records) => records.into_iter().map(Ok).collect::<Vec<_>>(),
                Err(error) => vec![Err(error)],
            }
        };
        Ok(stream::once(future).flat_map(stream::iter).boxed())
    }

    async fn gc(&self, heads: &[CommitId], keep_newer: SystemTime) -> BackendResult<()> {
        let mut ids = Vec::with_capacity(heads.len());
        for head in heads {
            if head == &self.root_commit_id {
                continue;
            }
            ids.push(convert::commit_id(head)?);
        }
        self.store
            .cache
            .flush()
            .map_err(|error| BackendError::Other(Box::new(error)))?;
        self.store
            .cache
            .gc(&ids, system_time_ms(keep_newer))
            .map_err(|error| BackendError::Other(Box::new(error)))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::Wake;

    use super::*;

    #[derive(Default)]
    struct CountingWake(AtomicUsize);

    impl Wake for CountingWake {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn counting_waker() -> (Waker, Arc<CountingWake>) {
        let counter = Arc::new(CountingWake::default());
        (Waker::from(Arc::clone(&counter)), counter)
    }

    fn poll_acquire(acquire: &mut AcquirePermit, waker: &Waker) -> Poll<SemaphorePermit> {
        let mut context = Context::from_waker(waker);
        Pin::new(acquire).poll(&mut context)
    }

    #[test]
    fn cancelled_waiter_does_not_lose_the_wakeup() {
        let semaphore = Arc::new(Semaphore::new(1));
        let noop = futures::task::noop_waker();
        let mut first = semaphore.acquire();
        let Poll::Ready(permit) = poll_acquire(&mut first, &noop) else {
            panic!("the sole permit is free");
        };
        let (waker_a, _wake_a) = counting_waker();
        let mut a = semaphore.acquire();
        assert!(poll_acquire(&mut a, &waker_a).is_pending());
        let (waker_b, counter_b) = counting_waker();
        let mut b = semaphore.acquire();
        assert!(poll_acquire(&mut b, &waker_b).is_pending());
        drop(a);
        drop(permit);
        assert!(
            counter_b.0.load(Ordering::SeqCst) > 0,
            "B was not woken although a permit is free"
        );
        assert!(
            poll_acquire(&mut b, &waker_b).is_ready(),
            "B acquires the freed permit"
        );
    }

    #[test]
    fn twice_polled_waiter_does_not_lose_the_wakeup() {
        let semaphore = Arc::new(Semaphore::new(1));
        let noop = futures::task::noop_waker();
        let mut first = semaphore.acquire();
        let Poll::Ready(permit) = poll_acquire(&mut first, &noop) else {
            panic!("the sole permit is free");
        };
        let (waker_a, _wake_a) = counting_waker();
        let mut a = semaphore.acquire();
        assert!(poll_acquire(&mut a, &waker_a).is_pending());
        assert!(poll_acquire(&mut a, &waker_a).is_pending());
        let (waker_b, counter_b) = counting_waker();
        let mut b = semaphore.acquire();
        assert!(poll_acquire(&mut b, &waker_b).is_pending());
        drop(permit);
        let Poll::Ready(a_permit) = poll_acquire(&mut a, &waker_a) else {
            panic!("A takes the freed permit");
        };
        drop(a_permit);
        assert!(
            counter_b.0.load(Ordering::SeqCst) > 0,
            "B was not woken although a permit is free"
        );
        assert!(
            poll_acquire(&mut b, &waker_b).is_ready(),
            "B acquires the freed permit"
        );
    }
}
