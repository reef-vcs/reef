# reef-objects

Reef's object format ([ADR 0128](../../docs/adr/0128-reef-object-backend.md), ticket R4.03): the five object kinds and their canonical encodings, BLAKE3 identities, the FastCDC chunker and its gear table, and the git object id recomputation the executor and migration use.

The user-facing format record is [docs/object-format.md](../../docs/object-format.md). The crate links no jj-lib, tokio, gRPC, protobuf or SQLite (`reef-testing`'s `crate_graph` holds it to that), so the executor and the phase-four store read and write objects without the daemon's stack.
