//! Reef's local object cache (ADR 0128 decisions 8 to 11, 13 and 15): packs and their locks, the
//! SQLite object index, `file_sizes`, `git_map` and `git_claims`, recovery, GC, compaction,
//! backup, index rebuild and the `ObjectSource`/`ObjectSink` seam.
//!
//! The crate links no jj-lib, tokio or tonic (`reef-testing`'s `crate_graph` holds it to that).
//! Pack locks use `flock`; keep the cache on a local filesystem where it excludes across processes.
//!
//! The object index opens every connection with `PRAGMA synchronous = FULL` (issue #702), so a
//! flush that returned has synced its pack and durably committed its rows and survives a power
//! loss (ADR 0128 decision 9). Content-derived file sizes wait in memory and commit in the same
//! flush transaction, so one flush costs one sync.
//!
//! [`ObjectCache::rebuild_index`] quarantines a damaged pack as `<stem>.pack.damaged` rather than
//! deleting it: these files are evidence for the operator, recovery and rebuild never remove
//! them, and `reef fsck` (R4.03 PR 12) reports them. A `<id>.pack.salvage` left by an interrupted
//! rebuild is removed by the next rebuild under its exclusive lock.

mod backup;
mod cache;
mod compact;
mod gc;
mod gitmap;
mod hook;
mod index;
mod pack;
mod rebuild;
mod recover;
mod source;
#[cfg(feature = "testing")]
pub mod testing;

pub use backup::BackupStats;
pub use cache::{CacheError, ObjectCache, Stat};
pub use gc::GcStats;
pub use gitmap::{GitMap, MapKind, Recorded};
pub use rebuild::RebuildStats;
pub use source::{Closure, ObjectSink, ObjectSource, SourceError, Want};
