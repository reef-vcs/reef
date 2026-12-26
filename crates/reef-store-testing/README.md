# reef-store-testing

The reference server for `reef.store.v1` and the conformance suite every store
builds against (R4.01, ADR 0127 decision 16).

- `MemoryStore` serves every `reef.store.v1` RPC over TLS on loopback, in
  memory. It is for tests, not a server anyone runs.
- `reef_store_testing::conformance::run` runs the named cases against any
  store endpoint and reports each failure or skip.
