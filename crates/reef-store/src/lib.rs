//! The Reef store server (R4.02, ADR 0129): `reef.store.v1` over Postgres and
//! an S3-compatible bucket.
//!
//! This part is the store without its listener: the [`bucket`] client, the
//! [`config`] it is built from, the [`clock`]s its timing rules read, the
//! operator's commands ([`init`], [`migrate`], [`rotate_key`] and
//! [`rewrap_keys`]), and [`Store`], a replica that owns its bucket through
//! the ownership fence and answers `RepositoryService`.

mod admin;
pub mod bucket;
pub mod clock;
pub mod config;
mod db;
mod keys;
mod ledger;
mod locks;
mod owner;
mod secrets;
mod store;
pub mod telemetry;
#[cfg(feature = "testing")]
pub mod testing;

pub use admin::{Initialized, init, migrate, rewrap_keys, rotate_key};
pub use db::DbError;
pub use db::migrate::MigrateError;
pub use keys::KeyError;
pub use store::{LoopEnded, StartError, Store};
