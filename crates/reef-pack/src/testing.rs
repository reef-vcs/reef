//! Deterministic crash and concurrency hooks (brief decision 4), exposed only with the
//! `testing` feature. Production builds never compile this module.

use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use crate::cache::{CacheError, ObjectCache};

/// A place in a write, recovery or GC step where a test can abort or pause the process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HookPoint {
    /// After a buffered flush appended its records to the pack and before `fdatasync`.
    AfterAppend,
    /// After `fdatasync` on the pack and before the transaction.
    AfterFdatasync,
    /// Inside the `IMMEDIATE` transaction, after its writes and before its commit.
    InsideTransaction,
    /// After the transaction committed and before the in-memory pending state is cleared.
    AfterCommit,
    /// After a new `.pack.tmp` was created and before its lock is tried.
    PackTmpCreated,
    /// After the exclusive lock on a new pack's temp file and before the header and rename.
    PackLockHeld,
    /// After renaming a new pack into place and before its `packs` row commits.
    PackRenamed,
    /// After committing a new pack's `packs` row.
    PackRowCommitted,
    /// After a damaged pack's `.pack.damaged` quarantine name is in place or reused.
    RebuildQuarantineLinked,
    /// After a salvage pack's records were written and synced to `.pack.salvage`.
    RebuildSalvageWritten,
    /// After a salvage pack was renamed into place and its directory synced.
    RebuildSalvageRenamed,
    /// After a rebuilt index was renamed over `index.sqlite3` and the directory synced.
    RebuildIndexSwapped,
    /// After the damaged pack's `.pack` name was unlinked and the directory synced.
    RebuildQuarantineUnlinked,
    /// After a compactor took the lock on a sealed pack.
    CompactionLockHeld,
    /// After copying a sealed pack's live records into the active pack and syncing it.
    CompactionCopied,
    /// Inside the transaction that moves a compacted pack's rows, before its commit.
    CompactionInsideTransaction,
    /// After the transaction that moves a compacted pack's rows committed.
    CompactionAfterCommit,
    /// After the old pack became retired and before its file is unlinked.
    CompactionBeforeUnlink,
    /// After GC's mark walk, before it selects rows to delete.
    GcAfterMark,
    /// After GC selected delete candidates, before its first delete transaction.
    GcBeforeDelete,
    /// After `backup_to` copied the index and before it copies the packs' prefixes.
    BackupAfterIndexCopy,
    /// After a locally written object (a file, tree, symlink or commit) was
    /// buffered by `ObjectCache::insert_local`.
    AfterLocalInsert,
    /// After one batch of `mark_on_store` committed.
    MarkBatchCommitted,
}

impl HookPoint {
    /// The point's stable name, used in child-process handshakes.
    pub fn name(self) -> &'static str {
        match self {
            HookPoint::AfterAppend => "AfterAppend",
            HookPoint::AfterFdatasync => "AfterFdatasync",
            HookPoint::InsideTransaction => "InsideTransaction",
            HookPoint::AfterCommit => "AfterCommit",
            HookPoint::PackTmpCreated => "PackTmpCreated",
            HookPoint::PackLockHeld => "PackLockHeld",
            HookPoint::PackRenamed => "PackRenamed",
            HookPoint::PackRowCommitted => "PackRowCommitted",
            HookPoint::RebuildQuarantineLinked => "RebuildQuarantineLinked",
            HookPoint::RebuildSalvageWritten => "RebuildSalvageWritten",
            HookPoint::RebuildSalvageRenamed => "RebuildSalvageRenamed",
            HookPoint::RebuildIndexSwapped => "RebuildIndexSwapped",
            HookPoint::RebuildQuarantineUnlinked => "RebuildQuarantineUnlinked",
            HookPoint::CompactionLockHeld => "CompactionLockHeld",
            HookPoint::CompactionCopied => "CompactionCopied",
            HookPoint::CompactionInsideTransaction => "CompactionInsideTransaction",
            HookPoint::CompactionAfterCommit => "CompactionAfterCommit",
            HookPoint::CompactionBeforeUnlink => "CompactionBeforeUnlink",
            HookPoint::GcAfterMark => "GcAfterMark",
            HookPoint::GcBeforeDelete => "GcBeforeDelete",
            HookPoint::BackupAfterIndexCopy => "BackupAfterIndexCopy",
            HookPoint::AfterLocalInsert => "AfterLocalInsert",
            HookPoint::MarkBatchCommitted => "MarkBatchCommitted",
        }
    }
}

/// A boundary a child test process aborts at with `std::process::abort()`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum CrashPoint {
    /// After the buffered flush appended its records and before `fdatasync`.
    AfterAppend,
    /// After `fdatasync` on the pack and before the transaction.
    AfterFdatasync,
    /// Inside the flush's transaction, after its writes and before commit.
    InsideTransaction,
    /// After the flush's transaction committed.
    AfterCommit,
    /// After the exclusive lock on a new pack's temp file (pack creation).
    PackLockHeld,
    /// After a new pack was renamed into place and before its row commits.
    PackRenamed,
    /// After a new pack's `packs` row committed.
    PackRowCommitted,
    /// After a damaged pack's `.pack.damaged` quarantine name is in place or reused.
    RebuildQuarantineLinked,
    /// After a salvage pack's records were written and synced to `.pack.salvage`.
    RebuildSalvageWritten,
    /// After a salvage pack was renamed into place and its directory synced.
    RebuildSalvageRenamed,
    /// After a rebuilt index was renamed over `index.sqlite3` and the directory synced.
    RebuildIndexSwapped,
    /// After the damaged pack's `.pack` name was unlinked and the directory synced.
    RebuildQuarantineUnlinked,
    /// After the compactor locked a sealed pack.
    CompactionLockHeld,
    /// After the compactor copied the sealed pack's live records into the active pack.
    CompactionCopied,
    /// Inside the transaction moving a compacted pack's rows, before commit.
    CompactionInsideTransaction,
    /// After the transaction moving a compacted pack's rows committed.
    CompactionAfterCommit,
    /// After the old pack became retired and before its file is unlinked.
    CompactionBeforeUnlink,
}

impl CrashPoint {
    /// Every crash point, in the order the tests run them.
    pub const ALL: &'static [CrashPoint] = &[
        CrashPoint::AfterAppend,
        CrashPoint::AfterFdatasync,
        CrashPoint::InsideTransaction,
        CrashPoint::AfterCommit,
        CrashPoint::PackLockHeld,
        CrashPoint::PackRenamed,
        CrashPoint::PackRowCommitted,
        CrashPoint::RebuildQuarantineLinked,
        CrashPoint::RebuildSalvageWritten,
        CrashPoint::RebuildSalvageRenamed,
        CrashPoint::RebuildIndexSwapped,
        CrashPoint::RebuildQuarantineUnlinked,
        CrashPoint::CompactionLockHeld,
        CrashPoint::CompactionCopied,
        CrashPoint::CompactionInsideTransaction,
        CrashPoint::CompactionAfterCommit,
        CrashPoint::CompactionBeforeUnlink,
    ];

    /// The point's stable name, passed to a child test process.
    pub fn name(self) -> &'static str {
        match self {
            CrashPoint::AfterAppend => "AfterAppend",
            CrashPoint::AfterFdatasync => "AfterFdatasync",
            CrashPoint::InsideTransaction => "InsideTransaction",
            CrashPoint::AfterCommit => "AfterCommit",
            CrashPoint::PackLockHeld => "PackLockHeld",
            CrashPoint::PackRenamed => "PackRenamed",
            CrashPoint::PackRowCommitted => "PackRowCommitted",
            CrashPoint::RebuildQuarantineLinked => "RebuildQuarantineLinked",
            CrashPoint::RebuildSalvageWritten => "RebuildSalvageWritten",
            CrashPoint::RebuildSalvageRenamed => "RebuildSalvageRenamed",
            CrashPoint::RebuildIndexSwapped => "RebuildIndexSwapped",
            CrashPoint::RebuildQuarantineUnlinked => "RebuildQuarantineUnlinked",
            CrashPoint::CompactionLockHeld => "CompactionLockHeld",
            CrashPoint::CompactionCopied => "CompactionCopied",
            CrashPoint::CompactionInsideTransaction => "CompactionInsideTransaction",
            CrashPoint::CompactionAfterCommit => "CompactionAfterCommit",
            CrashPoint::CompactionBeforeUnlink => "CompactionBeforeUnlink",
        }
    }

    /// The crash point with `name`, if any.
    pub fn from_name(name: &str) -> Option<CrashPoint> {
        Self::ALL.iter().copied().find(|point| point.name() == name)
    }

    fn hook(self) -> HookPoint {
        match self {
            CrashPoint::AfterAppend => HookPoint::AfterAppend,
            CrashPoint::AfterFdatasync => HookPoint::AfterFdatasync,
            CrashPoint::InsideTransaction => HookPoint::InsideTransaction,
            CrashPoint::AfterCommit => HookPoint::AfterCommit,
            CrashPoint::PackLockHeld => HookPoint::PackLockHeld,
            CrashPoint::PackRenamed => HookPoint::PackRenamed,
            CrashPoint::PackRowCommitted => HookPoint::PackRowCommitted,
            CrashPoint::RebuildQuarantineLinked => HookPoint::RebuildQuarantineLinked,
            CrashPoint::RebuildSalvageWritten => HookPoint::RebuildSalvageWritten,
            CrashPoint::RebuildSalvageRenamed => HookPoint::RebuildSalvageRenamed,
            CrashPoint::RebuildIndexSwapped => HookPoint::RebuildIndexSwapped,
            CrashPoint::RebuildQuarantineUnlinked => HookPoint::RebuildQuarantineUnlinked,
            CrashPoint::CompactionLockHeld => HookPoint::CompactionLockHeld,
            CrashPoint::CompactionCopied => HookPoint::CompactionCopied,
            CrashPoint::CompactionInsideTransaction => HookPoint::CompactionInsideTransaction,
            CrashPoint::CompactionAfterCommit => HookPoint::CompactionAfterCommit,
            CrashPoint::CompactionBeforeUnlink => HookPoint::CompactionBeforeUnlink,
        }
    }
}

type Handler = Arc<dyn Fn(HookPoint) + Send + Sync>;

struct State {
    armed: Option<CrashPoint>,
    handler: Option<Handler>,
}

fn state() -> MutexGuard<'static, State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    let mutex = STATE.get_or_init(|| {
        Mutex::new(State {
            armed: None,
            handler: None,
        })
    });
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Arms `point`, or disarms with `None`; reaching an armed point aborts the process.
pub fn arm(point: Option<CrashPoint>) {
    state().armed = point;
}

/// Installs a handler called at every hook point, or removes it with `None`.
pub fn set_handler(handler: Option<Box<dyn Fn(HookPoint) + Send + Sync>>) {
    state().handler = handler.map(Arc::from);
}

static NOW_OVERRIDE: AtomicI64 = AtomicI64::new(i64::MIN);

/// Fixes the cache's clock at `ms` Unix milliseconds, or returns to wall time with `None`.
pub fn set_now_ms(ms: Option<i64>) {
    NOW_OVERRIDE.store(ms.unwrap_or(i64::MIN), Ordering::SeqCst);
}

static RESYNC_CANDIDATES_HASHED: AtomicU64 = AtomicU64::new(0);
static RESYNC_BYTES_HASHED: AtomicU64 = AtomicU64::new(0);
static TRANSACTIONS: AtomicU64 = AtomicU64::new(0);

/// Resets the count of index transactions that committed.
pub fn reset_transactions() {
    TRANSACTIONS.store(0, Ordering::SeqCst);
}

/// How many index transactions committed since the last reset.
pub fn transactions() -> u64 {
    TRANSACTIONS.load(Ordering::SeqCst)
}

/// Counts one committed index transaction for the testing counters.
pub(crate) fn count_transaction() {
    TRANSACTIONS.fetch_add(1, Ordering::SeqCst);
}

/// Resets the counts of resync candidates and bytes that reached record verification.
pub fn reset_resync_candidates_hashed() {
    RESYNC_CANDIDATES_HASHED.store(0, Ordering::SeqCst);
    RESYNC_BYTES_HASHED.store(0, Ordering::SeqCst);
}

/// How many candidates resync read and hashed since the last reset.
pub fn resync_candidates_hashed() -> u64 {
    RESYNC_CANDIDATES_HASHED.load(Ordering::SeqCst)
}

/// How many claimed candidate bytes resync hashed since the last reset.
pub fn resync_bytes_hashed() -> u64 {
    RESYNC_BYTES_HASHED.load(Ordering::SeqCst)
}

pub(crate) fn count_resync_candidate_hashed(bytes: u64) {
    RESYNC_CANDIDATES_HASHED.fetch_add(1, Ordering::SeqCst);
    RESYNC_BYTES_HASHED.fetch_add(bytes, Ordering::SeqCst);
}

pub(crate) fn now_override() -> Option<i64> {
    let value = NOW_OVERRIDE.load(Ordering::SeqCst);
    (value != i64::MIN).then_some(value)
}

/// The cache's live index connection's `PRAGMA synchronous` value (2 is FULL).
pub fn index_synchronous(cache: &ObjectCache) -> i64 {
    cache.index_synchronous()
}

/// The cache's live index connection's `fullfsync` and `checkpoint_fullfsync` values.
pub fn index_fullfsync(cache: &ObjectCache) -> (i64, i64) {
    cache.index_fullfsync()
}

static PENDING_ENTRY_FLUSH_LIMIT: AtomicUsize = AtomicUsize::new(usize::MAX);

/// Overrides the pending-entry count at which the next insert or `set_file_size` flushes, or
/// restores the real bound with `None`.
pub fn set_pending_entry_flush_limit(limit: Option<usize>) {
    PENDING_ENTRY_FLUSH_LIMIT.store(limit.unwrap_or(usize::MAX), Ordering::SeqCst);
}

pub(crate) fn pending_entry_flush_limit_override() -> Option<usize> {
    let value = PENDING_ENTRY_FLUSH_LIMIT.load(Ordering::SeqCst);
    (value != usize::MAX).then_some(value)
}

pub(crate) fn hit(point: HookPoint) {
    let (armed, handler) = {
        let state = state();
        (state.armed, state.handler.clone())
    };
    if armed.is_some_and(|crash| crash.hook() == point) {
        std::process::abort();
    }
    if let Some(handler) = handler {
        handler(point);
    }
}

impl ObjectCache {
    /// How long a write waits for another connection's lock on the index, which a test that
    /// holds one keeps short.
    pub fn set_busy_timeout(&self, timeout: std::time::Duration) -> Result<(), CacheError> {
        Ok(self.index.conn().busy_timeout(timeout)?)
    }
}
