//! Reef's local object cache (ADR 0128 decisions 8 to 11, 13 and 15): packs and their locks, the
//! SQLite object index, `file_sizes`, `git_map`, `git_claims` and `git_exports`, recovery, GC,
//! compaction, backup, index rebuild, the `ObjectSource`/`ObjectSink` seam and the migrator's
//! record.
//!
//! The crate links no jj-lib, tokio or tonic (`reef-testing`'s `crate_graph` holds it to that).
//! Pack locks use `flock`; keep the cache on a local filesystem where it excludes across processes.
//!
//! The object index opens every connection with `PRAGMA synchronous = FULL` and, for macOS,
//! `PRAGMA fullfsync = ON` and `PRAGMA checkpoint_fullfsync = ON` so SQLite uses `F_FULLFSYNC`
//! instead of a plain `fsync()` that would miss the drive cache (no-ops on Linux). A flush that
//! returned has synced its pack and durably committed its rows, so it survives a power loss
//! (ADR 0128 decision 9). Content-derived file sizes wait in memory and commit in the same flush
//! transaction, so one flush costs one sync. In a release benchmark on an Apple M2 Max (1 KiB
//! blobs, batches of 1, 64 and 1,024 objects), macOS with fullfsync measured 118.6, 76.4 and
//! 22.7 flushes/s against 213.2, 116.8 and 21.4 for `NORMAL` on main; Linux is unchanged (the
//! pragmas are no-ops) at 204.6, 105.4 and 31.4 flushes/s.
//!
//! [`ObjectCache::rebuild_index`] quarantines a damaged pack as `<stem>.pack.damaged` rather than
//! deleting it: these files are evidence for the operator, recovery and rebuild never remove
//! them, and `reef fsck` (R4.03 PR 12) reports them. A `<id>.pack.salvage` left by an interrupted
//! rebuild is removed by the next rebuild under its exclusive lock.

mod backup;
mod cache;
mod compact;
mod exports;
mod gc;
mod gitmap;
mod hook;
mod index;
mod migration;
mod pack;
mod rebuild;
mod recover;
mod source;
#[cfg(feature = "testing")]
pub mod testing;

pub use backup::BackupStats;
pub use cache::{CacheError, ClearCount, Marks, ObjectCache, Reached, Stat, Walk};
pub use gc::GcStats;
pub use gitmap::{GitMap, MapKind, Recorded};
pub use migration::{Converted, MigrationRecord, check_databases};
pub use rebuild::RebuildStats;
pub use source::{Closure, ObjectSink, ObjectSource, SourceError, Want};
