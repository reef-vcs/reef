//! The storage-free rules of `reef.store.v1` (R4.02, ADR 0129 decision 1).
//!
//! Both `MemoryStore` and the store server drive this crate: limits, names,
//! errors, page and resume tokens, the rules of `CreateRepository`, object
//! verification and completeness, the closure walk, the `UpdateRefs` decision
//! procedure, fetch planners and frame
//! packing, subscription checks, the attestation check and merge, and the
//! gRPC layer that answers declared `reef.api.v1` paths `NOT_IMPLEMENTED`.

pub mod attest;
pub mod closure;
pub mod errors;
pub mod fetch;
pub mod grpc;
mod interned;
pub mod limits;
pub mod log;
pub mod names;
pub mod objects;
pub mod refs;
pub mod repository;
pub mod tokens;
