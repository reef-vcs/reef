# reef-store-core

The storage-free rules of the `reef.store.v1` protocol (R4.02, ADR 0129
decision 1). Both `MemoryStore` and the `reef-store` server drive this crate so
the reference store and the real server run one implementation: limits,
names, errors, page and resume tokens, object verification and completeness,
the closure walk, the `UpdateRefs` decision procedure, fetch planners and
frame packing, subscription checks, the attestation check and merge, and the
`NotImplementedLayer`.

The walkers are sans-IO state machines. The caller answers "the rows of these
ids" from a map or from SQL; the crate holds no async runtime, no storage and
no HashMap shared across callers beyond a walk's own state.
