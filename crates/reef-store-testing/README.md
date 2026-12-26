# reef-store-testing

The reference server for `reef.store.v1` and the conformance suite every store
builds against (R4.01, ADR 0127 decision 16).

- `MemoryStore` serves every `reef.store.v1` RPC over TLS on loopback, in
  memory. It is for tests, not a server anyone runs. It verifies
  Sigstore-certified attestations through `reef-evidence`'s `sigstore` feature
  against the embedded public-good root, or a root set with
  `MemoryStoreBuilder::sigstore_trusted_root`.
- `reef_store_testing::conformance::run` runs the named cases against any
  store endpoint and reports each failure or skip; `run_with` takes `Options`
  (`call_timeout`, default 30 s), so a misbehaving store fails its case rather
  than hanging the suite.
- `Control` is an in-process Rust trait for a store's clock, collector,
  restore, frame hooks, seeded log and protected bookmarks. Every case runs
  its hook-free assertions; when a store declines a hook, only the
  hook-dependent part reports `Skipped`, never `Passed`. An out-of-process
  server (R4.02) either runs the hook-dependent parts in-process or supplies a
  `Control` bridge from its test harness.
- The auth layer fails closed: a gRPC health, reflection or metrics service,
  or any other non-store service, must be declared in the access tables or
  mounted outside `AuthLayer`. The store serves no `reef.api.v1` service yet:
  declared `reef.api.v1` methods pass the layer and answer `UNIMPLEMENTED`
  until R4.11 and R4.13 serve them (with reason `NOT_IMPLEMENTED`), and
  undeclared methods answer `UNIMPLEMENTED` with reason `UNKNOWN_METHOD`.
