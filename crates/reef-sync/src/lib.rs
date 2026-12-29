//! The client of a `reef.store.v1` store (R4.03, ADR 0127).
//!
//! A [`Store`] is a connection made with a token bound to one URL and pin;
//! a [`Repository`] is one repository of it, checking every answer against
//! the position a [`PositionBook`] saved. A store is trusted for nothing:
//! answers are checked for shape and size, requests keep to the protocol's
//! limits, and a lost answer to an `UpdateRefs` is settled from the store's
//! log.
//!
//! The object fetches are not here, and nothing here decides what to push.

mod client;
mod details;
mod error;
mod position;
mod retry;

pub use client::{
    AttestationQuery, Credential, Frame, Limits, NewAttestation, ObjectState, RefList, RefUpdate,
    Repository, RepositoryInfo, Store, StoreInfo, StoreRef, StoreRemote, StoredAttestation,
    Subscription, Updated,
};
pub use error::{BoxError, Refusal, SyncError};
pub use position::{MemoryPositions, Position, PositionBook};
pub use reef_store_core::names::RefKey;
