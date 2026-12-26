//! Deterministic hook points used by the crash and concurrency tests (brief decision 4).
//!
//! Production builds compile every `hit` call to a no-op; only the `testing` feature reaches
//! the testing module's `hit`.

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
            HookPoint::CompactionLockHeld => "CompactionLockHeld",
            HookPoint::CompactionCopied => "CompactionCopied",
            HookPoint::CompactionInsideTransaction => "CompactionInsideTransaction",
            HookPoint::CompactionAfterCommit => "CompactionAfterCommit",
            HookPoint::CompactionBeforeUnlink => "CompactionBeforeUnlink",
            HookPoint::GcAfterMark => "GcAfterMark",
            HookPoint::GcBeforeDelete => "GcBeforeDelete",
            HookPoint::BackupAfterIndexCopy => "BackupAfterIndexCopy",
        }
    }
}

/// Reaches a hook point; a no-op unless the `testing` feature armed a crash or handler there.
pub(crate) fn hit(point: HookPoint) {
    #[cfg(feature = "testing")]
    crate::testing::hit(point);
    #[cfg(not(feature = "testing"))]
    {
        let _ = point;
    }
}
