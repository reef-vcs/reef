//! Reef's store protocol reference server and conformance suite (R4.01,
//! ADR 0127 decision 16).
//!
//! - [`memory`]: `MemoryStore`, an in-memory store serving every
//!   `reef.store.v1` RPC over TLS on loopback, pinned by SPKI.
//! - [`conformance`]: the named cases every store endpoint must pass, as a
//!   library so R4.02 runs the same suite against its server.
//!
//! The auth layer fails closed: a gRPC health, reflection or metrics service,
//! or any other non-store service, must be declared in the access tables or
//! mounted outside `AuthLayer`. The store serves no `reef.api.v1` service
//! yet: declared `reef.api.v1` methods pass the layer and answer
//! `UNIMPLEMENTED` until R4.11 and R4.13 serve them (with reason
//! `NOT_IMPLEMENTED`), and undeclared methods answer `UNIMPLEMENTED` with
//! reason `UNKNOWN_METHOD`.

pub mod conformance;
pub mod memory;

pub use memory::{MemoryStore, MemoryStoreBuilder, StoreError};

#[cfg(test)]
mod memory_store;
