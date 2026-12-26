# reef-pack

Reef's local object cache ([ADR 0128](../../docs/adr/0128-reef-object-backend.md), ticket R4.03): packs and their locks, the SQLite object index, `file_sizes`, `git_map` and `git_claims`, recovery, GC and compaction, backups, index rebuild, and the `ObjectSource` and `ObjectSink` seam.

The crate links no jj-lib, tokio or tonic (`reef-testing`'s `crate_graph` holds it to that), so the executor and the phase-four store can share it without the daemon's stack.
