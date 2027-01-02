//! Embedding of jj-lib. This module is the only place in Reef that talks to
//! jj-lib types directly; everything above it uses Reef's own types.
//!
//! The API is async because jj-lib's is, but the futures are not `Send` and
//! [`Repo`] is `Send` but not `Sync`: jj-lib holds trait objects without those
//! bounds across awaits. The futures also do blocking I/O. A tokio daemon
//! therefore cannot `tokio::spawn` them; it drives them on a dedicated thread,
//! for example `spawn_blocking(move || pollster::block_on(repo.snapshot(..)))`,
//! and moves a `Repo` between threads by ownership or behind a `Mutex`, never
//! shares one through an `Arc` alone (ADR 0008, R1.03).

/// The jj-lib version Reef is built against, recorded in backup manifests
/// (R1.18). The workspace pins jj-lib exactly; a test checks this against
/// `Cargo.lock`.
pub const JJ_LIB_VERSION: &str = "0.47.0";

pub mod annotate;
pub mod assignment;
pub mod comments;
pub mod conflict;
pub mod diff;
pub mod effects;
pub mod factories;
mod fence;
pub mod fetch;
pub mod files;
pub mod gc;
pub mod git;
pub mod git_check;
pub mod git_export;
mod git_tip;
mod git_tree;
pub mod history;
pub mod ignore;
pub mod land;
pub mod lifecycle;
pub mod log;
pub mod materialize;
pub mod migrate;
pub mod old_ids;
pub mod oplog;
pub mod outcome;
pub mod overlap;
pub mod projection;
pub mod push;
pub mod rebase;
pub mod reef_backend;
pub mod remote_view;
pub mod repo;
pub mod restore;
pub mod revert;
pub mod revset;
pub mod rewrite;
pub mod settings;
pub mod snapshot;
pub mod spec;
mod take_in;
pub mod tree_names;
pub mod undo;
pub mod workspace;

pub use factories::{BackendKind, NoSources, RemoteConfig, SourceResolver, store_factories};
pub use fence::{default_index_store, index_dir, op_heads_dir, op_store_dir};
pub use gc::{
    AbandonBlocked, CHECKOUT_LOCK_WAIT, CheckoutMove, CheckoutOutcome, GcError, GcOutcome,
    WorkingCopyCheckError,
};
pub use git::{ImportRefsError, ImportRefsOutcome};
pub use ignore::IgnoreSources;
pub use materialize::{MaterializeError, MaterializeStats, TreeStateEntry, TreeStateReadError};
pub use oplog::{OpKind, OpMeta};
pub use reef_backend::ReefBackend;
pub use repo::{
    ChangeIdHex, ChangeSummary, CommitIdHex, InitError, OpenError, OperationIdHex, ParseHexIdError,
    Repo, out_of_pack_slots, view_wc_commit,
};
pub use restore::RecreateWorkingCopyError;
pub use snapshot::{
    Behind, CameFrom, FullScanReason, PendingSnapshot, ScannedTree, SnapshotCommit, SnapshotError,
    SnapshotPlan, StartedOn, Unfinished, commit_snapshot,
};
pub use take_in::{TakeInError, TakenIn};
pub use tree_names::{CheckedTrees, TreeNameError, check_git_head_tree_names};

// Watchman (R1.14): jj-lib's monitor, and the client crate at the version
// jj-lib uses, for the daemon's trigger subscriptions.
#[cfg(feature = "watchman")]
pub use jj_lib::fsmonitor::watchman;
#[cfg(feature = "watchman")]
pub use watchman_client;

// jj-lib types the daemon names without depending on jj-lib: the repository
// thread's state (R1.03) and the cross-thread `Send + Sync` assertion on them.
pub use jj_lib::backend::BackendError;
pub use jj_lib::merged_tree::MergedTree;
pub use jj_lib::operation::Operation;
pub use jj_lib::repo::ReadonlyRepo;
// A store's lockfile path, for `Repo::file_id_at` (R1.20).
pub use jj_lib::repo_path::RepoPath;
pub use jj_lib::settings::UserSettings;
pub use jj_lib::working_copy::WorkingCopyStateError;
pub use workspace::{
    CheckoutSummary, CheckoutTreeError, CreateWorkspaceError, ForgetWorkspaceError,
    MovePointerError, PointerMove, ResolveError, Resolved, StartPoint,
};

#[cfg(test)]
mod tests {
    #[test]
    fn jj_lib_version_matches_the_lockfile() {
        let lock = include_str!("../../../../Cargo.lock");
        let pinned = lock
            .split("[[package]]")
            .find(|package| package.contains("name = \"jj-lib\""))
            .and_then(|package| {
                package
                    .lines()
                    .find_map(|line| line.strip_prefix("version = \""))
            })
            .and_then(|version| version.strip_suffix('"'));
        assert_eq!(pinned, Some(super::JJ_LIB_VERSION));
    }
}
