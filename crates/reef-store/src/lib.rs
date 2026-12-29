//! The Reef store server (R4.02, ADR 0129): `reef.store.v1` over Postgres and
//! an S3-compatible bucket.
//!
//! This part is the ground the server stands on: the [`bucket`] client, the
//! [`config`] it is built from, the [`clock`]s its timing rules read, and the
//! log field names in [`telemetry`].

pub mod bucket;
pub mod clock;
pub mod config;
pub mod telemetry;
