//! The Reef daemon: the long-running local service that owns snapshots,
//! workspaces, merge, and queries on behalf of agents.
//!
//! It hosts the typed API, workspace materialization backends, the lease
//! manager, filesystem watchers, and logging initialization. The data model
//! and merge logic live in `reef-lib`; this crate wires them into a service.
//! The `reef` binary (`reef-vcs`) does not depend on this crate: it talks to
//! the daemon through `reef-client`, which this crate re-exports as
//! [`client`] (R2.05).
//!
//! See <https://github.com/reef-vcs/reef> for the design document and roadmap.

pub mod artifacts;
pub mod assign;
pub mod backend;
pub(crate) mod base_moves;
pub mod build;
pub mod comments;
pub mod config;
pub mod conflict_signals;
pub mod daemon;
pub mod db;
pub mod disk;
pub mod error;
pub(crate) mod evidence;
pub mod executor;
pub mod fetch;
pub mod git;
pub mod history;
pub mod identity;
pub(crate) mod inbox;
pub mod landing;
pub mod lease;
pub mod lifecycle;
pub mod limits;
pub mod lock;
pub mod logging;
pub mod maintenance;
mod map;
pub mod model;
pub mod offline;
mod old_ids;
pub(crate) mod outbound;
pub mod overlap;
pub mod policy;
pub mod presence;
pub mod provenance;
pub mod publish;
pub(crate) mod push;
pub mod read;
pub mod rebase;
pub mod remote;
pub mod repo;
pub mod revert;
mod run;
pub mod server;
pub mod service;
pub mod snapshot;
pub mod spec;
pub mod store;
pub mod subscribe;
pub mod symbols;
pub mod sync;
pub mod test_changes;
#[cfg(feature = "testing")]
pub mod testing;
pub mod undo;
pub mod watcher;
pub mod web;
pub(crate) mod webhooks;
pub(crate) mod work;
pub mod workspace;

pub use reef_client as client;

pub use daemon::{AppState, Daemon, DaemonHandle, StartError};
pub use run::{DaemonArgs, exit_code, run_main, run_then_free_lock};
