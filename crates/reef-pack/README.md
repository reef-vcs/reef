# reef-pack

Reef's local object cache ([ADR 0128](../../docs/adr/0128-reef-object-backend.md), ticket R4.03): packs and their locks, the SQLite object index, `file_sizes`, `git_map` and `git_claims`, recovery, GC and compaction, backups, index rebuild, and the `ObjectSource` and `ObjectSink` seam.

The crate links no jj-lib, tokio or tonic (`reef-testing`'s `crate_graph` holds it to that), so the executor and the phase-four store can share it without the daemon's stack.

The object index opens every connection with `PRAGMA synchronous = FULL` (issue #702): a flush that returned has synced its pack and durably committed its rows, so it survives a power loss (ADR 0128 decision 9). Content-derived file sizes wait in memory and commit in the same flush transaction, so one flush costs one sync.

Index rebuild quarantines a damaged pack as `<stem>.pack.damaged` instead of deleting it. Those files are evidence for the operator, are never removed by recovery or rebuild, and `reef fsck` (R4.03 PR 12) reports them. Stale `<id>.pack.salvage` files from an interrupted rebuild are removed by the next rebuild.
