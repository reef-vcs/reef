//! Reef's local object cache (ADR 0128 decisions 8 to 11, 13 and 15): packs and their locks, the
//! SQLite object index, `file_sizes`, `git_map` and `git_claims`, recovery, GC, compaction,
//! backup, index rebuild and the `ObjectSource`/`ObjectSink` seam.

mod index;
mod rebuild;
