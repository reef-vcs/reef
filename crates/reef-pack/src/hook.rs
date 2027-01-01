//! Deterministic hook points used by the crash and concurrency tests (brief decision 4).
//!
//! Production builds compile every `hit` call to a no-op; only the `testing` feature reaches
//! the testing module's `hit` and its public `HookPoint`.

#[cfg(feature = "testing")]
pub(crate) use crate::testing::HookPoint;

/// A place in a write, recovery or GC step where a test built without the `testing` feature
/// still passes a marker to the no-op `hit`.
#[cfg(not(feature = "testing"))]
#[derive(Clone, Copy)]
pub(crate) enum HookPoint {
    AfterAppend,
    AfterFdatasync,
    InsideTransaction,
    AfterCommit,
    PackTmpCreated,
    PackLockHeld,
    PackRenamed,
    PackRowCommitted,
    RebuildQuarantineLinked,
    RebuildSalvageWritten,
    RebuildSalvageRenamed,
    RebuildIndexSwapped,
    RebuildQuarantineUnlinked,
    CompactionLockHeld,
    CompactionCopied,
    CompactionInsideTransaction,
    CompactionAfterCommit,
    CompactionBeforeUnlink,
    GcAfterMark,
    GcBeforeDelete,
    BackupAfterIndexCopy,
    AfterLocalInsert,
    MarkBatchCommitted,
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
