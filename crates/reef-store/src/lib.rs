//! The Reef store server (R4.02, ADR 0129): `reef.store.v1` over Postgres and
//! an S3-compatible bucket.
//!
//! [`Server`] listens over TLS and answers `RepositoryService` over a
//! [`Store`], a replica that owns its bucket through the ownership fence. It
//! bounds what a connection, an address, a token and a repository may hold, and
//! serves health, readiness and metrics on a port of their own.
//! Beside it are the [`bucket`] client, the [`config`] both are built from,
//! the [`clock`]s their timing rules read, and the operator's commands
//! ([`init`], [`migrate`], [`rotate_key`], [`rewrap_keys`], [`create_token`],
//! [`revoke_token`], [`list_tokens`] and [`pin`]).

mod admin;
mod auth;
pub mod bucket;
pub mod clock;
pub mod config;
mod db;
mod kept;
mod keys;
mod ledger;
mod limits;
mod listener;
mod locks;
mod metrics;
mod ops;
mod owner;
mod proxy;
mod secrets;
mod segment;
mod server;
mod service;
mod store;
mod streams;
mod subscribe;
pub mod telemetry;
#[cfg(feature = "testing")]
pub mod testing;
mod tls;
mod unproven;

pub use admin::{
    Initialized, NewToken, Rotated, TokenInfo, create_token, init, list_tokens, migrate, pin,
    revoke_token, rewrap_keys, rotate_key,
};
pub use db::DbError;
pub use db::migrate::MigrateError;
pub use kept::{NotOwner, Unnoted};
pub use keys::KeyError;
pub use ops::health;
pub use server::{Seams, Server, ServerHandle};
pub use store::{LoopEnded, StartError, Store};
pub use tls::TlsError;
