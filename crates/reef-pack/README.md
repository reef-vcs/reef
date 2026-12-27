# reef-pack

Reef's local object cache ([ADR 0128](../../docs/adr/0128-reef-object-backend.md), ticket R4.03): packs and their locks, the SQLite object index, `file_sizes`, `git_map` and `git_claims`, recovery, GC and compaction, backups, index rebuild, and the `ObjectSource` and `ObjectSink` seam.

The crate links no jj-lib, tokio or tonic (`reef-testing`'s `crate_graph` holds it to that), so the executor and the phase-four store can share it without the daemon's stack.

The object index opens every connection with `PRAGMA synchronous = FULL` and, on macOS, `PRAGMA fullfsync = ON` and `PRAGMA checkpoint_fullfsync = ON` so SQLite uses `F_FULLFSYNC` rather than a plain `fsync()` that misses the drive cache (the pragmas are no-ops on Linux; issue #702). A flush that returned has synced its pack and durably committed its rows, so it survives a power loss (ADR 0128 decision 9). Content-derived file sizes wait in memory and commit in the same flush transaction, so one flush costs one sync. In a release benchmark on an Apple M2 Max (1 KiB blobs, batches of 1, 64 and 1,024 objects), macOS with fullfsync measured 118.6, 76.4 and 22.7 flushes/s against 213.2, 116.8 and 21.4 for `NORMAL` on main; Linux is unchanged (the pragmas are no-ops) at 204.6, 105.4 and 31.4 flushes/s.

Index rebuild quarantines a damaged pack as `<stem>.pack.damaged` instead of deleting it. Those files are evidence for the operator, are never removed by recovery or rebuild, and `reef fsck` (R4.03 PR 12) reports them. Stale `<id>.pack.salvage` files from an interrupted rebuild are removed by the next rebuild.
