//! Reef's store protocol reference server and conformance suite (R4.01,
//! ADR 0127 decision 16).
//!
//! - [`memory`]: `MemoryStore`, an in-memory store serving every
//!   `reef.store.v1` RPC over TLS on loopback, pinned by SPKI.
//! - [`conformance`]: the named cases every store endpoint must pass, as a
//!   library so R4.02 runs the same suite against its server.

pub mod conformance;
pub mod memory;

pub use memory::{MemoryStore, MemoryStoreBuilder, StoreError};
