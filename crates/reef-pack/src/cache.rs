//! The local cache: `ObjectCache`, its packs, pending writes, verified reads, flushes and
//! file sizes (ADR 0128 decisions 8 to 10 and 13).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Write as _};
use std::ops::{Deref, DerefMut};
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;

use reef_error::{Classify, ErrorKind};
use reef_objects::git::{self, GitHash};
use reef_objects::object::{EntryValue, Object};
use reef_objects::{Kind, ObjectId, decode, kind_of};
use rusqlite::{Connection, OptionalExtension as _, params};

use crate::backup::{self, BackupStats};
use crate::gc::{self, GcStats};
use crate::gitmap::{self, GitMap, MapKind};
use crate::hook::{self, HookPoint};
use crate::index::{Index, Sharing};
use crate::migration::MigrationRecord;
use crate::pack::{self, PACK_HEADER_LEN, PACK_SEAL_BYTES, RecordReadError};
use crate::rebuild::{self, RebuildStats};
use crate::recover;
use crate::source::ObjectSink;

/// Flush once this many bytes are buffered for the active pack (8 MiB).
const FLUSH_BYTES: usize = 8 * 1024 * 1024;
/// Flush once pending file sizes and claims reach this many entries, so a reader that only
/// buffers sizes stays bounded.
const PENDING_ENTRY_FLUSH_LIMIT: usize = 65_536;
/// How many objects one transaction of [`ObjectCache::mark_on_store`] marks: a first push can
/// reach millions, and others wait for the index while one runs.
const MARK_BATCH: usize = 10_000;
/// How long marking lets go of the index between two batches. The lock is not handed to whoever
/// waits, so without it the next batch takes the lock back before a reader wakes.
const MARK_PAUSE: Duration = Duration::from_millis(1);
/// The pack format version written to `format`.
const FORMAT: &[u8] = b"1\n";

/// Why an object cache operation failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CacheError {
    /// Reading or writing a file failed.
    #[error("io: {0}")]
    Io(#[from] io::Error),
    /// SQLite failed.
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    /// An encoding is not a valid Reef object.
    #[error("invalid object: {0}")]
    Format(#[from] reef_objects::FormatError),
    /// The store directory has a format this build does not understand.
    #[error("unsupported cache format: {0}")]
    UnsupportedFormat(String),
    /// A caller supplied an invalid argument.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    /// The directory or one of its packs is in use by another operation.
    #[error("cache busy: {0}")]
    Busy(String),
    /// The index is missing while the cache directory exists; it must be rebuilt from the packs.
    #[error("the index is missing: {0}")]
    MissingIndex(String),
    /// The cache's state or bytes are corrupt.
    #[error("corrupt cache: {0}")]
    Corrupt(String),
    /// A walk reached an object the cache does not hold.
    #[error(
        "object {} is not in the cache, referred to by {}",
        .id.hex(),
        .referrer.map_or_else(|| "the caller".to_owned(), |referrer| referrer.hex())
    )]
    Absent {
        /// The absent object.
        id: ObjectId,
        /// The object that refers to it; `None` when the walk started there.
        referrer: Option<ObjectId>,
    },
}

impl CacheError {
    /// Whether another operation held what this one needed: trying again may succeed.
    pub fn is_busy(&self) -> bool {
        matches!(self, Self::Busy(_))
    }
}

impl Classify for CacheError {
    fn kind(&self) -> ErrorKind {
        match self {
            CacheError::Io(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                ErrorKind::PermissionDenied
            }
            CacheError::Io(_) => ErrorKind::Io,
            CacheError::Format(_) | CacheError::InvalidArgument(_) => ErrorKind::InvalidArgument,
            CacheError::UnsupportedFormat(_) => ErrorKind::Unsupported,
            CacheError::Busy(_) | CacheError::MissingIndex(_) => ErrorKind::Conflict,
            CacheError::Sqlite(_) | CacheError::Corrupt(_) => ErrorKind::Internal,
            CacheError::Absent { .. } => ErrorKind::NotFound,
        }
    }
}

/// What `stat` reports about an indexed object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stat {
    /// The object's kind.
    pub kind: Kind,
    /// The decoded encoding's length in bytes.
    pub raw_len: u32,
    /// Whether the store holds this object and its whole closure.
    pub on_store: bool,
    /// Unix milliseconds when the id was last written or refreshed.
    pub added_at_ms: i64,
}

/// How often the `on_store` marks of a cache had been cleared when it was read. A caller reads
/// it before it asks the store anything, and [`ObjectCache::mark_on_store`] marks nothing from
/// those answers once the marks were cleared since, by this instance or any other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClearCount(i64);

fn clear_count_in(conn: &Connection) -> Result<ClearCount, CacheError> {
    let clears = conn.query_row(
        "SELECT coalesce((SELECT clears FROM mark_clears WHERE id = 0), 0)",
        [],
        |row| row.get(0),
    )?;
    Ok(ClearCount(clears))
}

/// Whether [`ObjectCache::upload_order`] stops at an object marked as held by the store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Marks {
    /// The walk ends at a marked object, which is listed in [`Walk::marked`] and not entered.
    Trust,
    /// Every object is walked, for when a mark has proved wrong. The marks stay as they are.
    Ignore,
}

/// One object of [`ObjectCache::upload_order`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reached {
    /// The object.
    pub id: ObjectId,
    /// Its kind.
    pub kind: Kind,
    /// The decoded encoding's length in bytes.
    pub raw_len: u32,
    /// The object the walk reached it from; `None` for a root.
    pub referrer: Option<ObjectId>,
}

/// What [`ObjectCache::upload_order`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Walk {
    /// The objects walked, each after everything it references.
    pub order: Vec<Reached>,
    /// The marked objects the walk ended at, each once: what the marks say the store holds, for
    /// the caller to ask it about. 32 bytes each. The width of the trees that lead to them sets
    /// their number, not the number of commits walked. Empty with [`Marks::Ignore`].
    pub marked: Vec<ObjectId>,
}

/// Lowercase hex.
pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// The current time in Unix milliseconds, or the test clock under the `testing` feature.
pub(crate) fn now_ms() -> i64 {
    #[cfg(feature = "testing")]
    if let Some(ms) = crate::testing::now_override() {
        return ms;
    }
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
        })
}

/// An object's verified encoding waiting in memory for reads and for the next flush.
struct PendingEntry {
    encoding: Arc<[u8]>,
    on_store: bool,
    kind: Kind,
    raw_len: u32,
    added_at_ms: i64,
}

/// A `file_sizes` row waiting in memory for the next flush.
#[derive(Clone, Copy)]
enum PendingFileSize {
    /// A file's content length (source 1), which replaces any row already stored.
    Content(u64),
    /// A tree entry's recorded size (source 2), kept only when no row exists yet.
    Tree(u64),
}

#[derive(Clone)]
struct Claim {
    kind: MapKind,
    git_id: Vec<u8>,
    reef: ObjectId,
}

/// One verified object prepared for a pack record.
struct Prepared {
    id: ObjectId,
    kind: Kind,
    raw_len: u32,
    stored_len: i64,
    record: Vec<u8>,
    on_store: bool,
    local_tree: bool,
    content_size: Option<u64>,
    tree_entries: Vec<(ObjectId, u64)>,
    claims: Vec<Claim>,
}

struct Refresh {
    prepared: Prepared,
}

pub(crate) struct ActivePack {
    pub(crate) pack_id: i64,
    pub(crate) file: LockedFile,
    pub(crate) length: i64,
    pub(crate) live: i64,
}

/// The writer state of one instance: its own locked pack, its buffer and pending work.
pub(crate) struct WriterState {
    pub(crate) pack: Option<ActivePack>,
    buffer: Vec<u8>,
    new_records: Vec<Prepared>,
    refreshes: Vec<Refresh>,
    pending_claims: usize,
    /// Checked pairings waiting for the flush that saves their objects.
    pub(crate) pairings: HashMap<(MapKind, Vec<u8>), ObjectId>,
    buffer_written: bool,
}

impl WriterState {
    fn new() -> WriterState {
        WriterState {
            pack: None,
            buffer: Vec::new(),
            new_records: Vec::new(),
            refreshes: Vec::new(),
            pending_claims: 0,
            pairings: HashMap::new(),
            buffer_written: false,
        }
    }
}

fn pending_entry_flush_limit() -> usize {
    #[cfg(feature = "testing")]
    if let Some(limit) = crate::testing::pending_entry_flush_limit_override() {
        return limit;
    }
    PENDING_ENTRY_FLUSH_LIMIT
}

/// One backend instance's local object cache. Several may share a directory, in one process or
/// more; each writer holds the lock on its own pack for its life.
pub struct ObjectCache {
    pub(crate) dir: PathBuf,
    pub(crate) index: Index,
    pub(crate) writer: Mutex<WriterState>,
    pending: RwLock<HashMap<ObjectId, PendingEntry>>,
    pending_sizes: RwLock<HashMap<ObjectId, PendingFileSize>>,
    // A shared lock on `format` held for this instance's life; `rebuild_index` takes it
    // exclusively so it never replaces the index under a live instance.
    _instance_lock: LockedFile,
    // The migrator's record, looked for once, at the first read of an old id.
    record: OnceLock<Option<MigrationRecord>>,
}

/// A file whose `flock` is explicitly unlocked before its descriptor closes.
///
/// `flock` belongs to the open file description, which a concurrent fork+exec inherits before
/// exec. Calling `unlock()` before close releases the lock for every inherited copy too. std
/// opens files with `O_CLOEXEC` on Unix, so the inherited descriptor closes at exec.
pub(crate) struct LockedFile(File);

impl LockedFile {
    pub(crate) fn new(file: File) -> Self {
        Self(file)
    }

    pub(crate) fn file_mut(&mut self) -> &mut File {
        &mut self.0
    }
}

impl Deref for LockedFile {
    type Target = File;

    fn deref(&self) -> &File {
        &self.0
    }
}

impl DerefMut for LockedFile {
    fn deref_mut(&mut self) -> &mut File {
        &mut self.0
    }
}

impl Drop for LockedFile {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Syncs a directory so a rename or unlink in it survives power loss (N1).
pub(crate) fn sync_dir(path: &Path) -> Result<(), CacheError> {
    File::open(path)?.sync_all()?;
    Ok(())
}

/// Unlinks `path` and syncs its directory so the unlink survives power loss.
pub(crate) fn remove_file_synced(dir: &Path, path: &Path) -> Result<(), CacheError> {
    match std::fs::remove_file(path) {
        Ok(()) => sync_dir(dir),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn ensure_format(dir: &Path) -> Result<(), CacheError> {
    let format_path = dir.join("format");
    match std::fs::read(&format_path) {
        Ok(bytes) => {
            if bytes != FORMAT {
                return Err(CacheError::UnsupportedFormat(format!(
                    "format is {:?}, not \"1\\n\"",
                    String::from_utf8_lossy(&bytes)
                )));
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let tmp = dir.join(format!(
                "format.tmp.{}",
                pack::pack_name(&pack::random_pack_id())
            ));
            let mut file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&tmp)?;
            file.write_all(FORMAT)?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp, &format_path)?;
            sync_dir(dir)?;
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

fn has_pack_entries(packs_dir: &Path) -> Result<bool, CacheError> {
    if !packs_dir.exists() {
        return Ok(false);
    }
    Ok(std::fs::read_dir(packs_dir)?.next().is_some())
}

fn remove_sidecars(path: &Path) {
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(sidecar));
    }
}

fn remove_index_files(path: &Path) {
    let _ = std::fs::remove_file(path);
    remove_sidecars(path);
}

fn acquire_instance_lock(dir: &Path) -> Result<LockedFile, CacheError> {
    let file = LockedFile::new(OpenOptions::new().read(true).open(dir.join("format"))?);
    match file.try_lock_shared() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(CacheError::Busy(format!(
            "{} is in use by another cache operation (initialization or index rebuild); retry when it finishes",
            dir.display()
        ))),
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

pub(crate) fn lock_writer(writer: &Mutex<WriterState>) -> MutexGuard<'_, WriterState> {
    writer
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn read_pending(
    pending: &RwLock<HashMap<ObjectId, PendingEntry>>,
) -> RwLockReadGuard<'_, HashMap<ObjectId, PendingEntry>> {
    pending
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn write_pending(
    pending: &RwLock<HashMap<ObjectId, PendingEntry>>,
) -> RwLockWriteGuard<'_, HashMap<ObjectId, PendingEntry>> {
    pending
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn read_pending_sizes(
    pending: &RwLock<HashMap<ObjectId, PendingFileSize>>,
) -> RwLockReadGuard<'_, HashMap<ObjectId, PendingFileSize>> {
    pending
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn write_pending_sizes(
    pending: &RwLock<HashMap<ObjectId, PendingFileSize>>,
) -> RwLockWriteGuard<'_, HashMap<ObjectId, PendingFileSize>> {
    pending
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl ObjectCache {
    /// Creates the cache directory's `format`, `packs/` and `index.sqlite3` (or opens them if
    /// they exist) and recovers any dead packs. A directory that already holds packs but no
    /// index is refused: the index must be rebuilt from the packs, never created empty.
    pub fn init(dir: &Path) -> Result<Self, CacheError> {
        Self::init_as(dir, Sharing::Shared)
    }

    /// [`ObjectCache::init`] for a directory no other process may have open meanwhile, whose
    /// index is then not mapped, so losing its volume gives errors and no `SIGBUS`.
    pub fn init_unshared(dir: &Path) -> Result<Self, CacheError> {
        Self::init_as(dir, Sharing::Unshared)
    }

    fn init_as(dir: &Path, sharing: Sharing) -> Result<Self, CacheError> {
        std::fs::create_dir_all(dir.join("packs"))?;
        sync_dir(dir)?;
        sync_dir(&dir.join("packs"))?;
        ensure_format(dir)?;
        if dir.join("index.sqlite3").exists() {
            return Self::open_as(dir, sharing);
        }
        let packs_dir = dir.join("packs");
        let missing_index = || {
            CacheError::MissingIndex(format!(
                "{} has packs but no index.sqlite3; rebuild it with ObjectCache::rebuild_index",
                dir.display()
            ))
        };
        if has_pack_entries(&packs_dir)? {
            return Err(missing_index());
        }
        let format_file = LockedFile::new(OpenOptions::new().read(true).open(dir.join("format"))?);
        match format_file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                return Err(CacheError::Busy(format!(
                    "{} is being initialized by another process",
                    dir.display()
                )));
            }
            Err(TryLockError::Error(error)) => return Err(error.into()),
        }
        if dir.join("index.sqlite3").exists() {
            format_file.lock_shared()?;
            return Self::open_locked(dir, format_file, sharing);
        }
        if has_pack_entries(&packs_dir)? {
            return Err(missing_index());
        }
        let temp = dir.join("index.sqlite3.init");
        remove_index_files(&temp);
        let created = Index::create_at(&temp, sharing).and_then(Index::finish);
        if let Err(error) = created {
            remove_index_files(&temp);
            return Err(error);
        }
        remove_sidecars(&temp);
        std::fs::rename(&temp, dir.join("index.sqlite3"))?;
        sync_dir(dir)?;
        // Downgrade the exclusive lock already held on this descriptor to shared, so the
        // instance lock never passes through a released state.
        format_file.lock_shared()?;
        Self::open_locked(dir, format_file, sharing)
    }

    /// Opens an existing cache and recovers only packs whose lock it can take. A missing index
    /// is an error that points at `rebuild_index`.
    pub fn open(dir: &Path) -> Result<Self, CacheError> {
        Self::open_as(dir, Sharing::Shared)
    }

    /// [`ObjectCache::open`] for a directory no other process may have open meanwhile, as
    /// [`ObjectCache::init_unshared`] is.
    pub fn open_unshared(dir: &Path) -> Result<Self, CacheError> {
        Self::open_as(dir, Sharing::Unshared)
    }

    fn open_as(dir: &Path, sharing: Sharing) -> Result<Self, CacheError> {
        let format = std::fs::read(dir.join("format"))?;
        if format != FORMAT {
            return Err(CacheError::UnsupportedFormat(format!(
                "format is {:?}, not \"1\\n\"",
                String::from_utf8_lossy(&format)
            )));
        }
        let instance_lock = acquire_instance_lock(dir)?;
        Self::open_locked(dir, instance_lock, sharing)
    }

    fn open_locked(
        dir: &Path,
        instance_lock: LockedFile,
        sharing: Sharing,
    ) -> Result<Self, CacheError> {
        let index = Index::open(dir, sharing)?;
        recover::run(&index, &dir.join("packs"))?;
        Ok(ObjectCache {
            dir: dir.to_path_buf(),
            index,
            writer: Mutex::new(WriterState::new()),
            pending: RwLock::new(HashMap::new()),
            pending_sizes: RwLock::new(HashMap::new()),
            _instance_lock: instance_lock,
            record: OnceLock::new(),
        })
    }

    /// The migrator's record of this store: `Some` only where the repository was migrated
    /// from git. It grants nothing (see [`MigrationRecord`]).
    pub fn migration_record(&self) -> Result<Option<&MigrationRecord>, CacheError> {
        if let Some(found) = self.record.get() {
            return Ok(found.as_ref());
        }
        // A failure is not kept: "not migrated" unpins what was recorded under git ids.
        let opened = MigrationRecord::existing(&self.dir)?;
        Ok(self.record.get_or_init(|| opened).as_ref())
    }

    /// The only way in: hashes, decodes, and appends (or queues a refresh). A delivered tree
    /// records its files' sizes only with `on_store`, which is not a store's `COMPLETE` answer
    /// (see [`ObjectSink::put`]).
    pub fn insert(&self, encoding: &[u8], on_store: bool) -> Result<ObjectId, CacheError> {
        self.insert_impl(encoding, on_store, false)
    }

    /// Inserts an object this machine wrote (`write_file`, `write_tree`). It verifies exactly
    /// as [`ObjectCache::insert`] does and also records a tree's file sizes.
    pub fn insert_local(&self, encoding: &[u8], on_store: bool) -> Result<ObjectId, CacheError> {
        let id = self.insert_impl(encoding, on_store, true)?;
        hook::hit(HookPoint::AfterLocalInsert);
        Ok(id)
    }

    fn insert_impl(
        &self,
        encoding: &[u8],
        on_store: bool,
        local_tree: bool,
    ) -> Result<ObjectId, CacheError> {
        let id = ObjectId::of(encoding);
        let prepared = prepare(id, encoding, on_store, local_tree)?;
        let kind = prepared.kind;
        let raw_len = prepared.raw_len;
        let added_at_ms = now_ms();
        let encoding_arc: Arc<[u8]> = Arc::from(encoding);
        let mut writer = lock_writer(&self.writer);
        {
            let mut pending = write_pending(&self.pending);
            if let Some(entry) = pending.get_mut(&id) {
                if on_store && !entry.on_store {
                    entry.on_store = true;
                    set_prepared_on_store(&mut writer, &id, true);
                }
                queue_file_sizes(&prepared, &mut write_pending_sizes(&self.pending_sizes));
                let over = self.pending_entry_count(&writer) >= pending_entry_flush_limit();
                drop(pending);
                if over {
                    self.flush_locked(&mut writer)?;
                }
                return Ok(id);
            }
            let exists = self.index.exists(&id)?;
            if exists {
                queue_file_sizes(&prepared, &mut write_pending_sizes(&self.pending_sizes));
                pending.insert(
                    id,
                    PendingEntry {
                        encoding: encoding_arc,
                        on_store,
                        kind,
                        raw_len,
                        added_at_ms,
                    },
                );
                let claims = prepared.claims.len();
                writer.refreshes.push(Refresh { prepared });
                writer.pending_claims = writer.pending_claims.saturating_add(claims);
                let over = self.pending_entry_count(&writer) >= pending_entry_flush_limit();
                drop(pending);
                if over {
                    self.flush_locked(&mut writer)?;
                }
                return Ok(id);
            }
        }
        self.ensure_pack(&mut writer)?;
        queue_file_sizes(&prepared, &mut write_pending_sizes(&self.pending_sizes));
        let claims = prepared.claims.len();
        writer.buffer.extend_from_slice(&prepared.record);
        writer.new_records.push(prepared);
        writer.pending_claims = writer.pending_claims.saturating_add(claims);
        write_pending(&self.pending).insert(
            id,
            PendingEntry {
                encoding: encoding_arc,
                on_store,
                kind,
                raw_len,
                added_at_ms,
            },
        );
        if writer.buffer.len() >= FLUSH_BYTES
            || self.pending_entry_count(&writer) >= pending_entry_flush_limit()
        {
            self.flush_locked(&mut writer)?;
        }
        Ok(id)
    }

    fn pending_entry_count(&self, writer: &WriterState) -> usize {
        read_pending_sizes(&self.pending_sizes)
            .len()
            .saturating_add(writer.pending_claims)
            .saturating_add(writer.pairings.len())
    }

    /// Whether the object is saved here, or pending in this instance's next flush. The empty
    /// tree is never stored and always readable.
    pub(crate) fn holds(&self, id: &ObjectId) -> Result<bool, CacheError> {
        Ok(*id == ObjectId::EMPTY_TREE
            || read_pending(&self.pending).contains_key(id)
            || self.index.exists(id)?)
    }

    pub(crate) fn flush_if_full(&self, writer: &mut WriterState) -> Result<(), CacheError> {
        if self.pending_entry_count(writer) >= pending_entry_flush_limit() {
            self.flush_locked(writer)?;
        }
        Ok(())
    }

    /// Flushes if a checked pairing is waiting, so a read of the committed tables sees it.
    pub(crate) fn flush_pairings(&self) -> Result<(), CacheError> {
        let mut writer = lock_writer(&self.writer);
        if !writer.pairings.is_empty() {
            self.flush_locked(&mut writer)?;
        }
        Ok(())
    }

    /// Gets an object's verified encoding: pending first, then the index and its pack.
    pub fn get(&self, id: &ObjectId) -> Result<Option<Arc<[u8]>>, CacheError> {
        if let Some(entry) = read_pending(&self.pending).get(id) {
            return Ok(Some(Arc::clone(&entry.encoding)));
        }
        for attempt in 0..2 {
            let row: Option<(i64, i64, i64, i64, String)> = {
                let conn = self.index.conn();
                conn.query_row(
                    "SELECT o.kind, o.pack, o.offset, o.stored, p.name \
                     FROM objects o JOIN packs p ON p.pack = o.pack WHERE o.id = ?1",
                    params![id.as_bytes().as_slice()],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    },
                )
                .optional()?
            };
            let Some((kind, pack_id, offset, stored, name)) = row else {
                return Ok(None);
            };
            let path = self.dir.join("packs").join(format!("{name}.pack"));
            let offset = u64::try_from(offset)
                .map_err(|_| CacheError::Corrupt("negative object offset".to_owned()))?;
            let stored_u32 = u32::try_from(stored)
                .map_err(|_| CacheError::Corrupt("object stored length exceeds u32".to_owned()))?;
            match pack::read_record(&path, offset, stored_u32, id) {
                Ok(raw) => {
                    let raw_kind = kind_of(&raw).map(|found| i64::from(found.byte()));
                    if raw_kind != Ok(kind) {
                        let reason = format!("row kind {kind} does not match the record");
                        self.drop_corrupt_row(id, pack_id, offset, stored, &name, &reason)?;
                        return Ok(None);
                    }
                    return Ok(Some(Arc::from(raw)));
                }
                Err(RecordReadError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                    if attempt == 0 {
                        continue;
                    }
                    self.drop_corrupt_row(
                        id,
                        pack_id,
                        offset,
                        stored,
                        &name,
                        "the pack file is gone",
                    )?;
                    return Ok(None);
                }
                Err(RecordReadError::Io(error)) => return Err(error.into()),
                Err(RecordReadError::Corrupt(reason)) => {
                    self.drop_corrupt_row(id, pack_id, offset, stored, &name, &reason)?;
                    return Ok(None);
                }
            }
        }
        Ok(None)
    }

    fn drop_corrupt_row(
        &self,
        id: &ObjectId,
        pack_id: i64,
        offset: u64,
        stored: i64,
        name: &str,
        reason: &str,
    ) -> Result<(), CacheError> {
        tracing::warn!(
            id = %id.hex(),
            pack = %name,
            "dropping a corrupt object row: {reason}"
        );
        let offset = i64::try_from(offset).unwrap_or(i64::MAX);
        self.index.immediate(|conn| {
            let changed = conn.execute(
                "DELETE FROM objects WHERE id = ?1 AND pack = ?2 AND offset = ?3",
                params![id.as_bytes().as_slice(), pack_id, offset],
            )?;
            if changed == 1 {
                conn.execute(
                    "UPDATE packs SET live = MAX(live - ?1, 0) WHERE pack = ?2",
                    params![stored, pack_id],
                )?;
            }
            Ok(())
        })
    }

    /// Looks up an object's row without reading its bytes, consulting pending inserts too.
    pub fn stat(&self, id: &ObjectId) -> Result<Option<Stat>, CacheError> {
        let row: Option<(i64, i64, i64, i64)> = {
            let conn = self.index.conn();
            conn.query_row(
                "SELECT kind, raw_len, on_store, added_at FROM objects WHERE id = ?1",
                params![id.as_bytes().as_slice()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?
        };
        let Some((kind, raw_len, on_store, added_at)) = row else {
            let pending = read_pending(&self.pending);
            let Some(entry) = pending.get(id) else {
                return Ok(None);
            };
            return Ok(Some(Stat {
                kind: entry.kind,
                raw_len: entry.raw_len,
                on_store: entry.on_store,
                added_at_ms: entry.added_at_ms,
            }));
        };
        let kind_byte =
            u8::try_from(kind).map_err(|_| CacheError::Corrupt(format!("object kind {kind}")))?;
        let kind = Kind::from_byte(kind_byte)
            .ok_or_else(|| CacheError::Corrupt(format!("object kind {kind}")))?;
        let raw_len = u32::try_from(raw_len)
            .map_err(|_| CacheError::Corrupt("object raw_len exceeds u32".to_owned()))?;
        Ok(Some(Stat {
            kind,
            raw_len,
            on_store: on_store != 0,
            added_at_ms: added_at,
        }))
    }

    /// The content size recorded for a file id, if any. Pending writes are consulted first, as
    /// [`ObjectCache::stat`] consults pending inserts.
    pub fn file_size(&self, id: &ObjectId) -> Result<Option<u64>, CacheError> {
        let pending = read_pending_sizes(&self.pending_sizes).get(id).copied();
        if let Some(PendingFileSize::Content(size)) = pending {
            return Ok(Some(size));
        }
        let conn = self.index.conn();
        let size: Option<i64> = conn
            .query_row(
                "SELECT size FROM file_sizes WHERE id = ?1",
                params![id.as_bytes().as_slice()],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(value) = size {
            return u64::try_from(value)
                .map(Some)
                .map_err(|_| CacheError::Corrupt("a negative file size".to_owned()));
        }
        Ok(match pending {
            Some(PendingFileSize::Tree(size)) => Some(size),
            _ => None,
        })
    }

    /// Buffers a content length from this machine's own content (source 1), replacing any
    /// tree-derived size; the next flush commits it in the flush's transaction.
    pub fn set_file_size(&self, id: &ObjectId, size: u64) -> Result<(), CacheError> {
        if i64::try_from(size).is_err() {
            return Err(CacheError::InvalidArgument(
                "a file size exceeds i64".to_owned(),
            ));
        }
        let mut writer = lock_writer(&self.writer);
        write_pending_sizes(&self.pending_sizes).insert(*id, PendingFileSize::Content(size));
        if self.pending_entry_count(&writer) >= pending_entry_flush_limit() {
            self.flush_locked(&mut writer)?;
        }
        Ok(())
    }

    /// Writes buffered records to the active pack, syncs it and commits their rows, pending
    /// file sizes and checked pairings with `synchronous = FULL` (and `fullfsync` on macOS),
    /// so once it returns they survive a power loss.
    pub fn flush(&self) -> Result<(), CacheError> {
        let mut writer = lock_writer(&self.writer);
        self.flush_locked(&mut writer)
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one flush sequence: write, sync, one transaction, hooks in order"
    )]
    fn flush_locked(&self, writer: &mut WriterState) -> Result<(), CacheError> {
        let pending_sizes: Vec<(ObjectId, PendingFileSize)> =
            read_pending_sizes(&self.pending_sizes)
                .iter()
                .map(|(&id, &size)| (id, size))
                .collect();
        let has_objects = !writer.new_records.is_empty() || !writer.refreshes.is_empty();
        if !has_objects && pending_sizes.is_empty() && writer.pairings.is_empty() {
            return Ok(());
        }
        if has_objects && writer.pack.is_none() {
            self.ensure_pack(writer)?;
        }
        if !writer.new_records.is_empty() && !writer.buffer_written {
            let Some(pack) = writer.pack.as_mut() else {
                return Err(CacheError::Corrupt("no active pack".to_owned()));
            };
            let offset = u64::try_from(pack.length).unwrap_or(0);
            let written = (|| -> io::Result<()> {
                pack.file.write_all_at(&writer.buffer, offset)?;
                hook::hit(HookPoint::AfterAppend);
                pack.file.sync_data()?;
                hook::hit(HookPoint::AfterFdatasync);
                Ok(())
            })();
            if let Err(error) = written {
                let _ = pack.file.set_len(offset);
                let _ = pack.file.sync_data();
                writer.buffer_written = false;
                return Err(error.into());
            }
            writer.buffer_written = true;
        }
        let now = now_ms();
        let outcome = {
            let pack = writer.pack.as_mut();
            self.index.immediate(|conn| {
                let mut added_len = 0i64;
                let mut added_live = 0i64;
                if has_objects {
                    let Some(pack) = pack else {
                        return Err(CacheError::Corrupt("no active pack".to_owned()));
                    };
                    let base_length = pack.length;
                    let mut offset = base_length;
                    for prepared in &writer.new_records {
                        let changed = conn.execute(
                            "INSERT OR IGNORE INTO objects \
                             (id, kind, pack, offset, stored, raw_len, added_at, on_store) \
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                            params![
                                prepared.id.as_bytes().as_slice(),
                                i64::from(prepared.kind.byte()),
                                pack.pack_id,
                                offset,
                                prepared.stored_len,
                                i64::from(prepared.raw_len),
                                now,
                                i64::from(prepared.on_store),
                            ],
                        )?;
                        if changed == 1 {
                            added_live = added_live.saturating_add(prepared.stored_len);
                        }
                        apply_claims(conn, prepared)?;
                        offset = offset.saturating_add(prepared.stored_len);
                        added_len = added_len.saturating_add(prepared.stored_len);
                    }
                    let mut extra_written = false;
                    for refresh in &writer.refreshes {
                        let updated = conn.execute(
                            "UPDATE objects SET added_at = ?1 WHERE id = ?2",
                            params![now, refresh.prepared.id.as_bytes().as_slice()],
                        )?;
                        if updated == 1 {
                            if refresh.prepared.on_store {
                                conn.execute(
                                    "UPDATE objects SET on_store = 1 WHERE id = ?1",
                                    params![refresh.prepared.id.as_bytes().as_slice()],
                                )?;
                            }
                            apply_claims(conn, &refresh.prepared)?;
                        } else {
                            let row_offset = base_length.saturating_add(added_len);
                            pack.file.write_all_at(
                                &refresh.prepared.record,
                                u64::try_from(row_offset).unwrap_or(u64::MAX),
                            )?;
                            extra_written = true;
                            let changed = conn.execute(
                                "INSERT OR IGNORE INTO objects \
                                 (id, kind, pack, offset, stored, raw_len, added_at, on_store) \
                                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                                params![
                                    refresh.prepared.id.as_bytes().as_slice(),
                                    i64::from(refresh.prepared.kind.byte()),
                                    pack.pack_id,
                                    row_offset,
                                    refresh.prepared.stored_len,
                                    i64::from(refresh.prepared.raw_len),
                                    now,
                                    i64::from(refresh.prepared.on_store),
                                ],
                            )?;
                            if changed == 1 {
                                added_live = added_live.saturating_add(refresh.prepared.stored_len);
                            }
                            apply_claims(conn, &refresh.prepared)?;
                            added_len = added_len.saturating_add(refresh.prepared.stored_len);
                        }
                    }
                    if added_len != 0 || added_live != 0 {
                        conn.execute(
                            "UPDATE packs SET length = length + ?1, live = live + ?2 WHERE pack = ?3",
                            params![added_len, added_live, pack.pack_id],
                        )?;
                    }
                    if extra_written {
                        hook::hit(HookPoint::AfterAppend);
                        pack.file.sync_data()?;
                        hook::hit(HookPoint::AfterFdatasync);
                    }
                }
                apply_pending_file_sizes(conn, &pending_sizes)?;
                // After the object rows, so a pairing commits with or after its object.
                for ((kind, git_id), reef) in &writer.pairings {
                    gitmap::apply_pairing(conn, *kind, git_id, reef)?;
                }
                hook::hit(HookPoint::InsideTransaction);
                Ok((added_len, added_live))
            })
        };
        match outcome {
            Ok((added_len, added_live)) => {
                hook::hit(HookPoint::AfterCommit);
                if let Some(pack) = writer.pack.as_mut() {
                    pack.length = pack.length.saturating_add(added_len);
                    pack.live = pack.live.saturating_add(added_live);
                }
                writer.new_records.clear();
                writer.refreshes.clear();
                writer.pending_claims = 0;
                writer.pairings.clear();
                writer.buffer.clear();
                writer.buffer_written = false;
                write_pending(&self.pending).clear();
                write_pending_sizes(&self.pending_sizes).clear();
                let needs_seal = writer
                    .pack
                    .as_ref()
                    .is_some_and(|pack| pack.length >= PACK_SEAL_BYTES);
                if needs_seal {
                    self.seal_active(writer)?;
                }
                Ok(())
            }
            Err(error) => {
                if has_objects && let Some(pack) = writer.pack.as_mut() {
                    let _ = pack.file.set_len(u64::try_from(pack.length).unwrap_or(0));
                    let _ = pack.file.sync_data();
                }
                writer.buffer_written = false;
                Err(error)
            }
        }
    }

    pub(crate) fn seal_active(&self, writer: &mut WriterState) -> Result<(), CacheError> {
        let Some(pack) = writer.pack.as_ref() else {
            return Ok(());
        };
        let pack_id = pack.pack_id;
        self.index.immediate(|conn| {
            conn.execute(
                "UPDATE packs SET state = 1 WHERE pack = ?1",
                params![pack_id],
            )?;
            Ok(())
        })?;
        if let Some(pack) = writer.pack.take() {
            let _ = pack.file.unlock();
        }
        Ok(())
    }

    pub(crate) fn ensure_pack(&self, writer: &mut WriterState) -> Result<(), CacheError> {
        if writer.pack.is_some() {
            return Ok(());
        }
        let packs_dir = self.dir.join("packs");
        std::fs::create_dir_all(&packs_dir)?;
        loop {
            let id = pack::random_pack_id();
            let name = pack::pack_name(&id);
            let tmp_path = packs_dir.join(format!("{name}.pack.tmp"));
            let final_path = packs_dir.join(format!("{name}.pack"));
            let mut file = match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&tmp_path)
            {
                Ok(file) => LockedFile::new(file),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            };
            hook::hit(HookPoint::PackTmpCreated);
            match file.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => {
                    let _ = std::fs::remove_file(&tmp_path);
                    continue;
                }
                Err(TryLockError::Error(error)) => {
                    let _ = std::fs::remove_file(&tmp_path);
                    return Err(error.into());
                }
            }
            hook::hit(HookPoint::PackLockHeld);
            let header = pack::pack_header(&id);
            if let Err(error) = file.write_all(&header).and_then(|()| file.sync_data()) {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(error.into());
            }
            if let Err(error) = std::fs::rename(&tmp_path, &final_path) {
                let _ = std::fs::remove_file(&tmp_path);
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::AlreadyExists
                ) {
                    continue;
                }
                return Err(error.into());
            }
            sync_dir(&packs_dir)?;
            hook::hit(HookPoint::PackRenamed);
            let pack_id = self.index.immediate(|conn| {
                conn.execute(
                    "INSERT INTO packs (name, state, length, live) VALUES (?1, 0, ?2, 0)",
                    params![name, i64::try_from(PACK_HEADER_LEN).unwrap_or(32)],
                )?;
                Ok(conn.last_insert_rowid())
            });
            let pack_id = match pack_id {
                Ok(pack_id) => pack_id,
                Err(error) => {
                    let _ = std::fs::remove_file(&final_path);
                    let _ = sync_dir(&packs_dir);
                    return Err(error);
                }
            };
            hook::hit(HookPoint::PackRowCommitted);
            writer.pack = Some(ActivePack {
                pack_id,
                file,
                length: i64::try_from(PACK_HEADER_LEN).unwrap_or(32),
                live: 0,
            });
            return Ok(());
        }
    }

    /// How often the marks have been cleared so far.
    ///
    /// # Errors
    ///
    /// The index cannot be read.
    pub fn clear_count(&self) -> Result<ClearCount, CacheError> {
        clear_count_in(&self.index.conn())
    }

    /// Marks the listed objects as held by the store and their whole closure, unless the marks
    /// were cleared since `since` was read: then `false`, and none of them is left marked.
    ///
    /// It marks in batches, so that others get at the index between them. Each batch checks the
    /// count in its own transaction, and a clear between two takes back the earlier ones. A
    /// stop part way leaves fewer marks, each of them right.
    ///
    /// It flushes first and marks only saved rows. A mark that waited in this instance's
    /// buffer would be written after a [`ObjectCache::clear_on_store`] through another
    /// instance on the same directory.
    pub fn mark_on_store(&self, ids: &[ObjectId], since: ClearCount) -> Result<bool, CacheError> {
        self.flush()?;
        // In the index's order, so that each batch rewrites its own pages and not most of them.
        let mut ids = ids.to_vec();
        ids.sort_unstable();
        for batch in ids.chunks(MARK_BATCH) {
            let marked = self.index.immediate(|conn| {
                if clear_count_in(conn)? != since {
                    return Ok(false);
                }
                let mut mark =
                    conn.prepare_cached("UPDATE objects SET on_store = 1 WHERE id = ?1")?;
                for id in batch {
                    mark.execute(params![id.as_bytes().as_slice()])?;
                }
                Ok(true)
            })?;
            if !marked {
                return Ok(false);
            }
            hook::hit(HookPoint::MarkBatchCommitted);
            std::thread::sleep(MARK_PAUSE);
        }
        Ok(true)
    }

    /// Clears `on_store` on every row, and returns the count of clears with this one in it: the
    /// `since` for marks from answers the store gives from now on.
    pub fn clear_on_store(&self) -> Result<ClearCount, CacheError> {
        let mut writer = lock_writer(&self.writer);
        {
            let mut pending = write_pending(&self.pending);
            for entry in pending.values_mut() {
                entry.on_store = false;
            }
            for prepared in &mut writer.new_records {
                prepared.on_store = false;
            }
            for refresh in &mut writer.refreshes {
                refresh.prepared.on_store = false;
            }
        }
        self.index.immediate(|conn| {
            conn.execute("UPDATE objects SET on_store = 0", [])?;
            conn.execute(
                "INSERT INTO mark_clears (id, clears) VALUES (0, 1)
                 ON CONFLICT (id) DO UPDATE SET clears = clears + 1",
                [],
            )?;
            clear_count_in(conn)
        })
    }

    /// Ids reachable from `roots` by references, present here, with `on_store = 0`.
    pub fn local_only(&self, roots: &[ObjectId]) -> Result<Vec<ObjectId>, CacheError> {
        let mut seen: HashSet<ObjectId> = HashSet::new();
        let mut result: BTreeSet<ObjectId> = BTreeSet::new();
        let mut queue: Vec<ObjectId> = roots.to_vec();
        while let Some(id) = queue.pop() {
            if id == ObjectId::ROOT_COMMIT || id == ObjectId::EMPTY_TREE {
                continue;
            }
            if !seen.insert(id) {
                continue;
            }
            let (encoding, on_store) = {
                let pending = read_pending(&self.pending);
                if let Some(entry) = pending.get(&id) {
                    (Arc::clone(&entry.encoding), entry.on_store)
                } else {
                    drop(pending);
                    let Some(stat) = self.stat(&id)? else {
                        continue;
                    };
                    let Some(bytes) = self.get(&id)? else {
                        continue;
                    };
                    (bytes, stat.on_store)
                }
            };
            if !on_store {
                result.insert(id);
            }
            let object = decode(&encoding)?;
            queue.extend(object.references());
        }
        Ok(result.into_iter().collect())
    }

    /// Every object reachable from `roots` by references, each after everything it references,
    /// so that a store sent them in this order has each object's closure when it arrives, and the
    /// marked objects the walk ended at. A
    /// commit's first parent's history comes first, then its other parents', then its trees.
    ///
    /// An object the cache does not hold is [`CacheError::Absent`]. The walk keeps ids, never
    /// encodings, and no call stack grows with the length of the history.
    pub fn upload_order(&self, roots: &[ObjectId], marks: Marks) -> Result<Walk, CacheError> {
        enum Visit {
            Enter(ObjectId, Option<ObjectId>),
            Leave(Reached),
        }
        let mut stack: Vec<Visit> = roots
            .iter()
            .rev()
            .map(|&id| Visit::Enter(id, None))
            .collect();
        let mut seen: HashSet<ObjectId> = HashSet::new();
        let mut order = Vec::new();
        let mut marked = Vec::new();
        while let Some(visit) = stack.pop() {
            let (id, referrer) = match visit {
                Visit::Leave(reached) => {
                    order.push(reached);
                    continue;
                }
                Visit::Enter(id, referrer) => (id, referrer),
            };
            if id == ObjectId::ROOT_COMMIT || id == ObjectId::EMPTY_TREE || !seen.insert(id) {
                continue;
            }
            let absent = || CacheError::Absent { id, referrer };
            let stat = self.stat(&id)?.ok_or_else(absent)?;
            if marks == Marks::Trust && stat.on_store {
                marked.push(id);
                continue;
            }
            stack.push(Visit::Leave(Reached {
                id,
                kind: stat.kind,
                raw_len: stat.raw_len,
                referrer,
            }));
            // Neither refers to anything, so their bytes are left unread.
            if matches!(stat.kind, Kind::Blob | Kind::Symlink) {
                continue;
            }
            let encoding = self.get(&id)?.ok_or_else(absent)?;
            let references: Vec<ObjectId> = decode(&encoding)?.references().collect();
            // Reversed, so that the first reference is the next one walked.
            stack.extend(
                references
                    .into_iter()
                    .rev()
                    .filter(|reference| !seen.contains(reference))
                    .map(|reference| Visit::Enter(reference, Some(id))),
            );
        }
        Ok(Walk { order, marked })
    }

    /// Collects the local cache from `heads`, keeping rows newer than `keep_newer_ms`, then
    /// compacts under-full sealed packs (ADR 0128 decision 10).
    pub fn gc(&self, heads: &[ObjectId], keep_newer_ms: i64) -> Result<GcStats, CacheError> {
        gc::gc(self, heads, keep_newer_ms)
    }

    /// Copies the index with SQLite's backup API, then each listed pack up to its index length.
    pub fn backup_to(&self, dest: &Path) -> Result<BackupStats, CacheError> {
        backup::backup_to(self, dest)
    }

    /// Rebuilds `index.sqlite3` from the packs in `dir`.
    pub fn rebuild_index(dir: &Path) -> Result<RebuildStats, CacheError> {
        rebuild::rebuild_index(dir)
    }

    /// The checked pairings and claims of this cache.
    pub fn git_map(&self) -> GitMap<'_> {
        GitMap::new(self)
    }

    /// The index connection's `PRAGMA synchronous` value (2 is FULL), for the durability test.
    #[cfg(feature = "testing")]
    pub(crate) fn index_synchronous(&self) -> i64 {
        self.index.synchronous()
    }

    /// The index connection's `fullfsync` pragmas, for the durability test.
    #[cfg(feature = "testing")]
    pub(crate) fn index_fullfsync(&self) -> (i64, i64) {
        self.index.fullfsync()
    }
}

impl ObjectSink for ObjectCache {
    fn put(&self, encoding: &[u8], complete: bool) -> Result<ObjectId, CacheError> {
        self.insert(encoding, complete)
    }
}

impl Drop for ObjectCache {
    fn drop(&mut self) {
        let mut writer = lock_writer(&self.writer);
        let flushed = self.flush_locked(&mut writer).is_ok();
        if flushed && writer.pack.is_some() {
            let _ = self.seal_active(&mut writer);
        }
    }
}

fn prepare(
    id: ObjectId,
    encoding: &[u8],
    on_store: bool,
    local_tree: bool,
) -> Result<Prepared, CacheError> {
    let object = decode(encoding)?;
    let kind = kind_of(encoding)?;
    let mut content_size = None;
    let mut tree_entries = Vec::new();
    let mut claims = Vec::new();
    match &object {
        Object::Blob(content) => {
            content_size = Some(u64::try_from(content.len()).unwrap_or(u64::MAX));
        }
        Object::ChunkList(list) => {
            content_size = Some(list.total_size);
        }
        Object::Tree(tree) => {
            for entry in &tree.entries {
                if let EntryValue::File { id, size, .. } = &entry.value {
                    tree_entries.push((*id, *size));
                }
            }
        }
        Object::Commit(commit) if !commit.git_origin.is_empty() => {
            if let Ok(tree_git_id) = git::origin_tree(commit.git_origin) {
                let hash_kind = match tree_git_id.len() {
                    20 => Some(GitHash::Sha1),
                    32 => Some(GitHash::Sha256),
                    _ => None,
                };
                if let Some(hash_kind) = hash_kind
                    && let Ok(commit_git_id) = git::commit_id(hash_kind, commit.git_origin)
                    && let Some(first_tree) = commit.trees.first()
                {
                    claims.push(Claim {
                        kind: MapKind::Commit,
                        git_id: commit_git_id,
                        reef: id,
                    });
                    claims.push(Claim {
                        kind: MapKind::Tree,
                        git_id: tree_git_id,
                        reef: *first_tree,
                    });
                }
            }
        }
        _ => {}
    }
    let record = pack::encode_record(&id, encoding)?;
    let stored_len = i64::try_from(record.len())
        .map_err(|_| CacheError::Corrupt("a record exceeds i64".to_owned()))?;
    let raw_len = u32::try_from(encoding.len())
        .map_err(|_| CacheError::Corrupt("an encoding exceeds u32".to_owned()))?;
    Ok(Prepared {
        id,
        kind,
        raw_len,
        stored_len,
        record,
        on_store,
        local_tree,
        content_size,
        tree_entries,
        claims,
    })
}

fn queue_file_sizes(prepared: &Prepared, pending: &mut HashMap<ObjectId, PendingFileSize>) {
    if let Some(size) = prepared.content_size {
        pending.insert(prepared.id, PendingFileSize::Content(size));
    }
    if prepared.local_tree || prepared.on_store {
        for &(file_id, size) in &prepared.tree_entries {
            pending
                .entry(file_id)
                .or_insert(PendingFileSize::Tree(size));
        }
    }
}

fn apply_pending_file_sizes(
    conn: &Connection,
    pending: &[(ObjectId, PendingFileSize)],
) -> Result<(), CacheError> {
    for &(id, pending_size) in pending {
        match pending_size {
            PendingFileSize::Content(size) => {
                let size = i64::try_from(size)
                    .map_err(|_| CacheError::Corrupt("a content size exceeds i64".to_owned()))?;
                conn.execute(
                    "INSERT INTO file_sizes (id, size, source) VALUES (?1, ?2, 1) \
                     ON CONFLICT(id) DO UPDATE SET size = excluded.size, source = 1",
                    params![id.as_bytes().as_slice(), size],
                )?;
            }
            PendingFileSize::Tree(size) => {
                let size = i64::try_from(size)
                    .map_err(|_| CacheError::Corrupt("a tree file size exceeds i64".to_owned()))?;
                conn.execute(
                    "INSERT OR IGNORE INTO file_sizes (id, size, source) VALUES (?1, ?2, 2)",
                    params![id.as_bytes().as_slice(), size],
                )?;
            }
        }
    }
    Ok(())
}

fn apply_claims(conn: &Connection, prepared: &Prepared) -> Result<(), CacheError> {
    for claim in &prepared.claims {
        conn.execute(
            "INSERT OR IGNORE INTO git_claims (kind, git_id, reef_id) \
             SELECT ?1, ?2, ?3 WHERE NOT EXISTS (\
               SELECT 1 FROM git_map WHERE kind = ?1 AND git_id = ?2 AND reef_id = ?3\
             )",
            params![
                claim.kind.as_u8(),
                claim.git_id.as_slice(),
                claim.reef.as_bytes().as_slice()
            ],
        )?;
    }
    Ok(())
}

fn set_prepared_on_store(writer: &mut WriterState, id: &ObjectId, on_store: bool) {
    for prepared in &mut writer.new_records {
        if prepared.id == *id {
            prepared.on_store = on_store;
        }
    }
    for refresh in &mut writer.refreshes {
        if refresh.prepared.id == *id {
            refresh.prepared.on_store = on_store;
        }
    }
}
