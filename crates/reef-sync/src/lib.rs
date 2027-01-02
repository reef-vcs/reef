//! The client of a `reef.store.v1` store (R4.03, ADR 0127).
//!
//! A [`Store`] is a connection made with a token bound to one URL and pin;
//! a [`Repository`] is one repository of it, checking every answer against
//! the position a [`PositionBook`] saved. A store is trusted for nothing:
//! answers are checked for shape and size, requests keep to the protocol's
//! limits, and a lost answer to an `UpdateRefs` is settled from the store's
//! log.
//!
//! [`Repository::push`] sends a ref and what it reaches from a local cache.
//! The object fetches are not here, and nothing here decides what to push.
//!
//! One case a push cannot mend by itself: an object the cache marks `on_store`
//! is deleted from the store after the push asked about it, with an
//! unanchored-object quota nearly full. Every run then fails with
//! [`PushError::Quota`] until the repository's quota is raised, or until the
//! store has collected the earlier uploads, which takes at least a day with no
//! push asking about them.

mod client;
mod details;
mod error;
mod position;
mod push;
mod retry;

pub use client::{
    AttestationBatches, AttestationQuery, Confirmation, Credential, Frame, Limits, NewAttestation,
    ObjectHold, ObjectState, RefList, RefUpdate, Repository, RepositoryInfo, Store, StoreInfo,
    StoreRef, StoreRemote, StoredAttestation, Subscription, Updated,
};
pub use error::{BoxError, Refusal, SyncError};
pub use position::{MemoryPositions, Position, PositionBook};
pub use push::{Push, PushError, PushHost, PushId, Pushed};
pub use reef_store_core::limits::{MAX_CHANGE_IDS, MAX_WITNESSES};
pub use reef_store_core::names::RefKey;
