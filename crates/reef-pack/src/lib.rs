//! Reef's local object cache (ADR 0128 decisions 8 to 11, 13 and 15): packs and their locks, the
//! SQLite object index, `file_sizes`, `git_map` and `git_claims`, recovery, GC, compaction,
//! backup, index rebuild and the `ObjectSource`/`ObjectSink` seam.
//!
//! The crate links no jj-lib, tokio or tonic (`reef-testing`'s `crate_graph` holds it to that).
//! Pack locks use `flock`; keep the cache on a local filesystem where it excludes across processes.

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
