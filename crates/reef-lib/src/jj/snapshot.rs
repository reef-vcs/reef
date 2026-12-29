//! Snapshotting the working copy into the working-copy commit.
//!
//! A snapshot has three steps, so a daemon can run each on the thread that
//! owns what it touches (ADR 0012, R1.13):
//!
//! 1. [`Repo::begin_snapshot`] locks the working copy, checks it against the
//!    loaded repository (the staleness policy, ADR 0018), and scans the
//!    files. It runs on the workspace's thread and returns a
//!    [`PendingSnapshot`] holding the lock.
//! 2. [`commit_snapshot`] records the scanned tree in a transaction. It runs
//!    wherever the repository's head lives and needs only the plain-data
//!    [`SnapshotPlan`].
//! 3. [`PendingSnapshot::finish`] saves the working-copy state at the new
//!    operation, back on the workspace's thread.
//!
//! [`Repo::snapshot`] runs the three in one place.
//!
//! # Carried snapshots
//!
//! A stale working copy with edits of its own is not always ADR 0018's
//! divergence. When Reef itself moved the workspace's working-copy commit
//! (a write, issue #80 and ADR 0039, or another workspace's snapshot that
//! rebased it, ADR 0084), the snapshot records the three-way merge of the
//! commit's tree and the files on disk, over the tree of the commit the
//! working copy was checked out from, as a rewrite of the view's commit,
//! instead of diverging. Who moved it is read from the operation log
//! ([`moved_by_reef`]), at the head the snapshot scans with or commits on:
//! nothing is handed from the mover to the workspace. The merged tree also
//! holds the mover's changes, which are not on disk:
//! [`PendingSnapshot::check_out_carried`] writes them after the commit and
//! before [`PendingSnapshot::finish`].
//!
//! # Narrowed scans
//!
//! A caller that knows which paths changed passes them to
//! [`Repo::begin_snapshot`] (R1.30, ADR 0026). The working copy is still
//! locked, and its freshness checked, as for any snapshot; a fresh working
//! copy with a working-copy commit in the view is then scanned through a
//! second, narrowed load of its tree state: jj's test monitor
//! (`FsmonitorSettings::Test`) given each path and, for each, the
//! `.gitignore` under it, which jj turns into a rescan of everything under
//! the path. A path covers itself and, if it is or was a directory,
//! everything under it, on disk and in the recorded tree, so deletions under
//! it are found too. [`PendingSnapshot::finish`] saves that tree state before
//! jj saves the operation. The locked working copy itself is not scanned, so
//! jj's `finish` saves only the operation, and the in-memory working copy
//! keeps the tree it was locked with: `Repo::recorded_tree` reads the
//! recorded one from disk.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use futures::{StreamExt as _, TryStreamExt as _};
use jj_lib::backend::{BackendError, ChangeId, CommitId, MergedTreeValue, Timestamp, TreeId};
use jj_lib::commit::Commit;
use jj_lib::conflict_labels::ConflictLabels;
use jj_lib::fsmonitor::FsmonitorSettings;
use jj_lib::gitignore::GitIgnoreError;
use jj_lib::local_working_copy::{LocalWorkingCopy, TreeState, TreeStateError, TreeStateSettings};
use jj_lib::matchers::{EverythingMatcher, NothingMatcher};
use jj_lib::merge::{Diff, Merge};
use jj_lib::merged_tree::MergedTree;
use jj_lib::merged_tree_builder::MergedTreeBuilder;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::{OpStoreError, OperationId};
use jj_lib::operation::Operation;
use jj_lib::ref_name::{WorkspaceName, WorkspaceNameBuf};
use jj_lib::repo::{ReadonlyRepo, Repo as _, RewriteRootCommit};
use jj_lib::repo_path::{RepoPath, RepoPathBuf};
use jj_lib::revset::{ResolvedRevsetExpression, RevsetEvaluationError};
use jj_lib::transaction::TransactionCommitError;
use jj_lib::working_copy::{
    CheckoutError, ResetError, SnapshotOptions, SnapshotStats, UntrackedReason,
    WorkingCopyFreshness, WorkingCopyStateError,
};
use jj_lib::workspace::LockedWorkspace;

use super::ignore::IgnoreSources;
use super::oplog::{OpKind, OpMeta};
use super::reef_backend::ReefBackend;
use super::repo::{ChangeIdHex, CommitIdHex, OperationIdHex, ReadError, Repo};
use super::revset::{self, Destinations, ImmutableHead, RevisionError};
use super::settings::{SettingsError, max_new_file_size};
use crate::error::{Classify, ErrorKind, classify_by_source};
use crate::telemetry::elapsed_ms;

/// Why a new file was left untracked by a snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum UntrackedReasonKind {
    /// The file is larger than `snapshot.max-new-file-size`.
    FileTooLarge {
        /// Size of the file in bytes.
        size: u64,
        /// The configured limit in bytes.
        max_size: u64,
    },
    /// The file does not match the auto-track matcher. Reef tracks
    /// everything, so this does not occur yet.
    NotAutoTracked,
}

/// How long each phase of a snapshot took.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SnapshotTiming {
    /// Locking the working copy, loading its saved state, reading the
    /// working-copy commit, walking the files, and hashing changed ones.
    pub scan: Duration,
    /// Writing the new working-copy commit and rebasing its descendants.
    pub write: Duration,
    /// Committing the operation and saving the working-copy state.
    pub commit: Duration,
}

/// Result of [`Repo::snapshot`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotOutcome {
    /// False if the tree was unchanged, in which case no operation was written.
    pub changed: bool,
    /// The new head operation if `changed`, else the current one.
    pub op_id: OperationIdHex,
    /// The working-copy commit after the snapshot.
    pub wc_commit: CommitIdHex,
    /// New files left untracked, by repository-relative path.
    pub untracked: Vec<(String, UntrackedReasonKind)>,
    /// Phase durations.
    pub stats: SnapshotTiming,
}

/// Why a snapshot could not be planned against the loaded repository.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Behind {
    /// The working copy was updated at an operation newer than the loaded
    /// one.
    WorkingCopyNewer,
    /// The working copy's operation and the loaded one are siblings: two
    /// operation heads exist until a load at head merges them.
    SiblingOperation,
}

/// Failure to snapshot the working copy.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SnapshotError {
    /// The repository must be reloaded at head and the snapshot retried.
    /// Nothing was written.
    #[error("working copy is at operation {wc_op} but the repo is loaded at {repo_op}")]
    RepoBehind {
        /// How the two operations relate.
        kind: Behind,
        /// The operation recorded in the working-copy state.
        wc_op: OperationIdHex,
        /// The operation the [`Repo`] is loaded at.
        repo_op: OperationIdHex,
    },
    /// The commit the workspace last snapshotted is not in the store, so
    /// there is nothing to rewrite or recover from.
    #[error("commit {0} is not in the store")]
    ExpectedCommitMissing(CommitIdHex),
    /// An operation id handed back to [`PendingSnapshot::finish`] is not one.
    #[error("{0} is not an operation id")]
    InvalidOperationId(OperationIdHex),
    /// Settings needed for the snapshot were invalid.
    #[error("invalid snapshot settings")]
    Settings(#[from] SettingsError),
    /// An ignore file could not be read.
    #[error("failed to read ignore files")]
    Ignores(#[from] GitIgnoreError),
    /// The working-copy state could not be locked, read, or saved.
    #[error("failed to lock or save the working-copy state")]
    WorkingCopyState(#[from] WorkingCopyStateError),
    /// A narrowed scan's tree state could not be read or saved.
    #[error("failed to read or save the working-copy state")]
    TreeState(#[from] TreeStateError),
    /// The operation log could not be read to check the working copy's
    /// freshness.
    #[error("failed to read the operation log")]
    OpStore(#[from] OpStoreError),
    /// Walking the working copy failed.
    #[error("failed to snapshot the working copy")]
    Snapshot(#[from] jj_lib::working_copy::SnapshotError),
    /// Updating a stale, unedited working copy to its rewritten commit
    /// failed.
    #[error("failed to update the working copy to its rewritten commit")]
    Checkout(#[from] CheckoutError),
    /// Recording a commit's conflicts in the working-copy state failed.
    #[error("failed to record the snapshot's conflicts in the working-copy state")]
    Reset(#[from] ResetError),
    /// The working-copy commit could not be read.
    #[error(transparent)]
    Read(#[from] ReadError),
    /// Writing the new commit or rebasing descendants failed.
    #[error("failed to write the snapshot commit")]
    Backend(#[from] BackendError),
    /// The working-copy commit is the root commit, which cannot be rewritten.
    #[error("the working-copy commit is the root commit")]
    RootCommit(#[from] RewriteRootCommit),
    /// The operation could not be committed.
    #[error("failed to commit the snapshot operation")]
    Commit(#[from] TransactionCommitError),
    /// A file a carried snapshot's check-out, or a read-back's, would
    /// overwrite changed on disk after the scan; nothing was checked out
    /// (ADR 0039, ADR 0124).
    #[error("{0} changed after the scan; not overwriting it")]
    ChangedAfterScan(String),
    /// Whether the commit to rewrite is immutable could not be learned
    /// (issue #248).
    #[error("failed to check whether the working-copy commit is immutable")]
    Immutability(#[source] RevisionError),
}

impl Classify for SnapshotError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::RepoBehind { .. }
            | Self::ChangedAfterScan(_)
            | Self::RootCommit(_)
            | Self::Checkout(CheckoutError::ConcurrentCheckout) => ErrorKind::Conflict,
            Self::ExpectedCommitMissing(_) => ErrorKind::NotFound,
            Self::InvalidOperationId(_)
            | Self::Snapshot(jj_lib::working_copy::SnapshotError::InvalidUtf8SymlinkTarget {
                ..
            }) => ErrorKind::InvalidArgument,
            Self::Settings(error) => error.kind(),
            Self::Read(error) => error.kind(),
            Self::Ignores(error) => classify_by_source(error),
            Self::WorkingCopyState(error) => classify_by_source(error),
            Self::TreeState(error) => classify_by_source(error),
            Self::OpStore(error) => classify_by_source(error),
            Self::Snapshot(error) => classify_by_source(error),
            Self::Checkout(error) => classify_by_source(error),
            Self::Reset(error) => classify_by_source(error),
            Self::Backend(error) => classify_by_source(error),
            Self::Commit(error) => classify_by_source(error),
            Self::Immutability(error) => error.kind(),
        }
    }
}

/// A carried snapshot's commit whose check-out failed: the commit holds
/// `disk`, the tree that snapshot scanned (with any conflicts it read back),
/// and the files do not hold the rest of the commit yet (ADR 0039). Kept by
/// the workspace and given to its next [`Repo::begin_snapshot`], which
/// measures its edits from `disk` rather than from the commit the working
/// copy was checked out from, so they are not taken twice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unfinished {
    /// The commit that snapshot wrote.
    pub commit: CommitIdHex,
    /// The tree it scanned, with conflicts read back into it.
    pub disk: ScannedTree,
    /// The tree it scanned on disk before it read conflicts back into `disk`.
    /// A later scan that matches it at a path where `disk` differs still holds
    /// the conflict as markers, so that path measures its edit from the
    /// markers rather than from the conflict (issue #574).
    pub scanned: ScannedTree,
}

/// A tree by its ids and conflict labels: plain data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScannedTree {
    /// The tree.
    pub tree_ids: Merge<TreeId>,
    /// Its conflict labels.
    pub labels: ConflictLabels,
}

/// What a scan found and how to record it: plain data, so it crosses from
/// the workspace's thread to the repository's.
#[derive(Clone, Debug)]
pub struct SnapshotPlan {
    /// The jj workspace, `reef-<id>` for a Reef workspace.
    pub workspace_name: String,
    /// The commit to rewrite: the view's working-copy commit, or, when
    /// diverging, the commit the workspace last snapshotted. When
    /// recovering, the commit the workspace last snapshotted, which is not
    /// rewritten.
    pub rewrite_of: CommitIdHex,
    /// The scanned tree.
    pub tree_ids: Merge<TreeId>,
    /// The scanned tree's conflict labels.
    pub labels: ConflictLabels,
    /// `rewrite_of` is no longer the view's working-copy commit, and the
    /// scan neither checked that commit out nor carried onto it (ADR 0018),
    /// whether or not the workspace had edits.
    pub divergent: bool,
    /// `Some(parents)`: the view has no working-copy commit for the
    /// workspace, so a new commit on `parents`, with a new change id, is
    /// created instead of a rewrite.
    pub recover: Option<Vec<CommitIdHex>>,
    /// `Some(disk)`: the scan was carried onto `rewrite_of`, the commit
    /// Reef moved the workspace to ([`moved_by_reef`]): `tree_ids` is the merge,
    /// and `disk` is the tree on disk it merged, to merge over again if the
    /// check-out fails ([`Unfinished`]).
    pub carried: Option<ScannedTree>,
    /// `Some(scanned)`: the scan read conflicts back, and this is the tree it
    /// read on disk before it did. The daemon keeps it beside `carried` in
    /// [`Unfinished`] if the check-out fails (issue #574).
    pub scanned: Option<ScannedTree>,
    /// `Some`: `rewrite_of` is immutable (on `trunk()` or under a tag), so
    /// the scanned tree is recorded as a new commit on it, with a new change
    /// id, and the working copy moves there, rather than rewriting a commit
    /// that has landed (issue #248). `divergent` is then false.
    pub started_on: Option<StartedOn>,
}

/// The immutable commit a snapshot started a new change on (issue #248).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartedOn {
    /// The commit: the new commit's parent.
    pub commit: CommitIdHex,
    /// What made it immutable.
    pub head: ImmutableHead,
}

/// The locked working copy after a scan, from [`Repo::begin_snapshot`].
/// Holds the working-copy lock until [`PendingSnapshot::finish`] (or drop,
/// which saves nothing).
pub struct PendingSnapshot<'a> {
    locked: LockedWorkspace<'a>,
    plan: SnapshotPlan,
    changed: bool,
    adopted: bool,
    head_op: OperationIdHex,
    wc_commit: Option<CommitIdHex>,
    wc_change: Option<ChangeIdHex>,
    untracked: Vec<(String, UntrackedReasonKind)>,
    scan: Duration,
    load: Duration,
    walk: Duration,
    updated_files: u32,
    narrowed: Option<Narrowed>,
    /// Why the scan was not narrowed, when it was not.
    full_reason: Option<FullScanReason>,
    /// [`PendingSnapshot::check_out_carried`] ran.
    checked_out: bool,
    /// For a carried scan, each file its check-out would overwrite or
    /// remove, as the scan left it.
    stamps: Vec<(PathBuf, Option<Stamp>)>,
    /// The tree the scan read on disk.
    scanned: MergedTree,
    /// The workspace's root.
    root: PathBuf,
    /// The scan read conflicts back that it had read as text ([`reread`]),
    /// and the snapshot is not carried: [`PendingSnapshot::finish`] records
    /// them in the working-copy state, so the next scan parses them.
    read_back: Option<ReadBack>,
}

/// What [`PendingSnapshot::finish`] needs to record a read-back.
struct ReadBack {
    repo: Arc<ReadonlyRepo>,
    name: WorkspaceNameBuf,
    record: Record,
}

/// How the working-copy state comes to record the conflicts of the
/// workspace's commit that a scan read back.
enum Record {
    /// By a reset to the commit, which writes no file. A reset records no
    /// marker length, so the next scan parses with jj's shortest, and it
    /// replaces the file state wherever the commit's tree differs from the
    /// scanned one, which for trees of different arity is at every
    /// conflict. So only where that is right: each conflict read back is
    /// written with the shortest markers, the working copy holds no
    /// conflict of its own, and the commit's tree is the one read back.
    Reset,
    /// By a check-out of the commit, which records each conflict's marker
    /// length, and writes the files read back, at these paths, again.
    CheckOut(Vec<RepoPathBuf>),
}

/// Why a scan walked every tracked file rather than the paths given to
/// [`Repo::begin_snapshot`] (R2.23).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FullScanReason {
    /// No paths were given.
    NotAsked,
    /// A path cannot be narrowed to (the root, `..`, not UTF-8, a macOS
    /// spelling that cannot be read), or the working copy is not jj's local
    /// one.
    NotNarrowable,
    /// The working copy is stale against the view: ADR 0018's adopt,
    /// divergent and carried arms scan everything.
    Stale,
    /// The view has no working-copy commit for the workspace: the recover
    /// arm scans everything.
    NoWorkingCopyCommit,
}

/// What a file on disk looked like, to tell whether it changed: a writer
/// changes at least one of these.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: Option<SystemTime>,
    symlink: bool,
    #[cfg(unix)]
    inode: (u64, i64, i64),
}

impl Stamp {
    /// `path`'s stamp; `None` when nothing is there.
    fn of(path: &Path) -> Option<Self> {
        let metadata = std::fs::symlink_metadata(path).ok()?;
        #[cfg(unix)]
        let inode = {
            use std::os::unix::fs::MetadataExt as _;
            (metadata.ino(), metadata.ctime(), metadata.ctime_nsec())
        };
        Some(Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
            symlink: metadata.file_type().is_symlink(),
            #[cfg(unix)]
            inode,
        })
    }
}

/// A narrowed scan's own load of the tree state, saved by
/// [`PendingSnapshot::finish`] (see the module docs).
struct Narrowed {
    tree_state: TreeState,
    /// The scan changed it: files, the tree, or refreshed file metadata.
    dirty: bool,
    /// Loading it.
    load: Duration,
}

impl std::fmt::Debug for PendingSnapshot<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingSnapshot")
            .field("plan", &self.plan)
            .field("changed", &self.changed)
            .field("adopted", &self.adopted)
            .field("head_op", &self.head_op)
            .field("narrowed", &self.narrowed.is_some())
            .finish_non_exhaustive()
    }
}

impl PendingSnapshot<'_> {
    /// Whether an operation must record the scan: the scanned tree differs
    /// from `rewrite_of`'s, the change diverges, or the workspace is
    /// recovered.
    pub fn changed(&self) -> bool {
        self.changed
    }

    /// Whether the working copy was stale with no edits of its own and was
    /// updated on disk to the view's working-copy commit. No operation is
    /// needed; [`PendingSnapshot::finish`] at [`PendingSnapshot::head_op`],
    /// which is what updates the working copy when the scan read a
    /// conflict of the commit back.
    pub fn adopted(&self) -> bool {
        self.adopted
    }

    /// What to record when [`PendingSnapshot::changed`].
    pub fn plan(&self) -> &SnapshotPlan {
        &self.plan
    }

    /// Flushes the Reef object cache this scan wrote its files and trees
    /// into, so a commit made through a different store instance (after the
    /// repository reopened) sees them. No-op on the git backend.
    pub fn flush_reef_cache(&self) -> Result<(), SnapshotError> {
        if let Some(backend) = self.scanned.store().backend_impl::<ReefBackend>() {
            backend.cache().flush().map_err(|error| {
                SnapshotError::Backend(BackendError::WriteObject {
                    object_type: "snapshot",
                    source: Box::new(error),
                })
            })?;
        }
        Ok(())
    }

    /// Whether the scan was carried onto a write's commit
    /// ([`SnapshotPlan::carried`]): after [`commit_snapshot`], call
    /// [`PendingSnapshot::check_out_carried`] before
    /// [`PendingSnapshot::finish`].
    pub fn carried(&self) -> bool {
        self.changed && self.plan.carried.is_some()
    }

    /// Checks `commit`, the carried snapshot's new commit in `repo`, out on
    /// disk: the paths where the merge differs from the files scanned, the
    /// write's own and any conflicted. Returns the files it updated, added
    /// or removed. A file among them that changed on disk since the scan is
    /// [`SnapshotError::ChangedAfterScan`], with nothing checked out: jj's
    /// check-out would overwrite it unread. A commit merged again when it
    /// was committed ([`onto_moved`]) has paths the scan took no stamp of:
    /// each must still hold, byte for byte, what the scan read.
    pub async fn check_out_carried(
        &mut self,
        repo: &ReadonlyRepo,
        commit: &CommitIdHex,
    ) -> Result<u32, SnapshotError> {
        let commit = commit_by_hex(repo, commit).await?;
        self.stamps_hold()?;
        if let Some(path) = self.changed_unstamped(&commit.tree()).await? {
            return Err(SnapshotError::ChangedAfterScan(path.display().to_string()));
        }
        self.updated_files = check_out(&mut self.locked, &commit).await?;
        self.checked_out = true;
        Ok(self.updated_files)
    }

    /// [`SnapshotError::ChangedAfterScan`] for the first stamped file that
    /// changed on disk since its stamp.
    fn stamps_hold(&self) -> Result<(), SnapshotError> {
        match self
            .stamps
            .iter()
            .find(|(path, stamp)| Stamp::of(path) != *stamp)
        {
            Some((path, _)) => Err(SnapshotError::ChangedAfterScan(path.display().to_string())),
            None => Ok(()),
        }
    }

    /// Checks `commit` out, whose tree has the files at `paths` read back
    /// as conflicts ([`reread`]), so the working-copy state records each
    /// conflict with its marker length (#571). jj's check-out writes the
    /// files at `paths` again, and those of the conflicts the scan read
    /// when the arity or the labels differ. One that changed on disk since
    /// the scan is [`SnapshotError::ChangedAfterScan`], with nothing
    /// checked out.
    async fn check_out_read_back(
        &mut self,
        paths: &[RepoPathBuf],
        commit: &Commit,
    ) -> Result<(), SnapshotError> {
        let store = self.scanned.store();
        for path in paths {
            let scanned = self.scanned.path_value(path).await?;
            let on_disk = path.to_fs_path_unchecked(&self.root);
            if !holds(store, path, &scanned, &on_disk).await? {
                return Err(SnapshotError::ChangedAfterScan(
                    on_disk.display().to_string(),
                ));
            }
        }
        self.stamps_hold()?;
        check_out(&mut self.locked, commit).await?;
        Ok(())
    }

    /// The first file the check-out of `merged` would overwrite or remove,
    /// with no stamp, that no longer holds what the scan read. The
    /// check-out diffs from the locked working copy's tree: the scanned
    /// tree after a full scan, but the tree before the scan after a
    /// narrowed one, whose paths are then checked too.
    async fn changed_unstamped(
        &mut self,
        merged: &MergedTree,
    ) -> Result<Option<PathBuf>, BackendError> {
        let stamped: HashSet<&Path> = self.stamps.iter().map(|(path, _)| path.as_path()).collect();
        let store = self.scanned.store();
        let mut seen = HashSet::new();
        let mut diff = self.scanned.diff(merged, &EverythingMatcher);
        while let Some(entry) = diff.next().await {
            let before = entry.values?.before;
            // jj's check-out skips a file it does not track.
            if !before.is_present() {
                continue;
            }
            let path = entry.path.to_fs_path_unchecked(&self.root);
            if !stamped.contains(path.as_path())
                && !holds(store, &entry.path, &before, &path).await?
            {
                return Ok(Some(path));
            }
            seen.insert(entry.path);
        }
        if self.narrowed.is_none() {
            return Ok(None);
        }
        let old = self.locked.locked_wc().old_tree().clone();
        let mut diff = old.diff(merged, &EverythingMatcher);
        while let Some(entry) = diff.next().await {
            entry.values?;
            if seen.contains(&entry.path) {
                continue;
            }
            let path = entry.path.to_fs_path_unchecked(&self.root);
            if stamped.contains(path.as_path()) {
                continue;
            }
            let scanned = self.scanned.path_value(&entry.path).await?;
            let holds = if scanned.is_present() {
                holds(store, &entry.path, &scanned, &path).await?
            } else {
                std::fs::symlink_metadata(&path).is_err()
            };
            if !holds {
                return Ok(Some(path));
            }
        }
        Ok(None)
    }

    /// New files the scan left untracked, by repository-relative path.
    pub fn untracked(&self) -> &[(String, UntrackedReasonKind)] {
        &self.untracked
    }

    /// How long locking, the freshness check, and the scan took.
    pub fn scan_time(&self) -> Duration {
        self.scan
    }

    /// Whether the scan covered only the paths given to
    /// [`Repo::begin_snapshot`] (see the module docs).
    pub fn narrowed(&self) -> bool {
        self.narrowed.is_some()
    }

    /// Why the scan was not narrowed; `None` when it was.
    pub fn full_reason(&self) -> Option<FullScanReason> {
        self.full_reason
    }

    /// The part of [`PendingSnapshot::scan_time`] spent locking the working
    /// copy, which makes jj re-read its whole tree state from disk, and for
    /// a narrowed scan reading it once more (R1.30).
    pub fn load_time(&self) -> Duration {
        self.load
    }

    /// The part of [`PendingSnapshot::scan_time`] spent walking the files and
    /// hashing changed ones (R1.30).
    pub fn walk_time(&self) -> Duration {
        self.walk
    }

    /// The operation the repository was loaded at when the scan began: what
    /// to finish at when nothing is committed.
    pub fn head_op(&self) -> &OperationIdHex {
        &self.head_op
    }

    /// The view's working-copy commit at [`PendingSnapshot::head_op`]; the
    /// workspace's commit after an unchanged or adopted snapshot. `None`
    /// when the view has none (the workspace was forgotten).
    pub fn wc_commit(&self) -> Option<&CommitIdHex> {
        self.wc_commit.as_ref()
    }

    /// The change of [`PendingSnapshot::wc_commit`].
    pub fn wc_change(&self) -> Option<&ChangeIdHex> {
        self.wc_change.as_ref()
    }

    /// Files the adopt branch, or [`PendingSnapshot::check_out_carried`],
    /// updated, added, or removed on disk; zero otherwise, and for an adopt
    /// after a read-back.
    pub fn updated_files(&self) -> u32 {
        self.updated_files
    }

    /// Saves the working-copy state at `op_id`: the new operation after
    /// [`commit_snapshot`], or [`PendingSnapshot::head_op`] when
    /// [`PendingSnapshot::changed`] is false. Releases the lock. After a
    /// scan that read a conflict back, records it first, by a reset to the
    /// workspace's commit at `op_id` or a check-out of it (ADR 0124); a
    /// file the check-out writes again that changed on disk since the scan
    /// is [`SnapshotError::ChangedAfterScan`], with nothing saved.
    pub async fn finish(mut self, op_id: &OperationIdHex) -> Result<(), SnapshotError> {
        let id = OperationId::try_from_hex(op_id.as_str())
            .ok_or_else(|| SnapshotError::InvalidOperationId(op_id.clone()))?;
        debug_assert!(
            !self.carried() || self.checked_out,
            "a carried snapshot is checked out before its state is saved"
        );
        if let Some(read_back) = self.read_back.take()
            && !self.checked_out
        {
            let commit = last_own_commit(&read_back.repo, &id, &read_back.name).await?;
            match read_back.record {
                Record::Reset => self.locked.locked_wc().reset(&commit).await?,
                Record::CheckOut(paths) => self.check_out_read_back(&paths, &commit).await?,
            }
        }
        // The tree state before the operation, as jj's own `finish` orders
        // them: a crash between the two leaves a working copy whose files
        // already are its commit's, which the next snapshot adopts.
        if let Some(mut narrowed) = self.narrowed
            && narrowed.dirty
        {
            narrowed.tree_state.save()?;
        }
        self.locked.finish(id).await?;
        Ok(())
    }
}

/// What [`commit_snapshot`] wrote.
#[derive(Clone)]
pub struct SnapshotCommit {
    /// The repository at the new operation.
    pub repo: Arc<ReadonlyRepo>,
    /// The new operation.
    pub op_id: OperationIdHex,
    /// The new working-copy commit.
    pub commit_id: CommitIdHex,
    /// Its change: `rewrite_of`'s, or a new one when recovering or starting
    /// on an immutable commit.
    pub change_id: ChangeIdHex,
    /// Its tree, in lowercase hex; `None` when the tree is conflicted
    /// (R3.04's provenance records it).
    pub tree_id: Option<String>,
    /// The commit it rewrote: `rewrite_of`; `None` when recovering or
    /// starting on an immutable commit.
    pub rewrote: Option<CommitIdHex>,
    /// The immutable commit it started a new change on, instead of
    /// rewriting it (#248): the plan's, or one that landed between the scan
    /// and the commit.
    pub started_on: Option<CommitIdHex>,
    /// The rewritten commit was not the head's working-copy commit for the
    /// workspace, so the change is marked divergent; it can still have only
    /// one visible commit (ADR 0089). True when the plan said so, and also
    /// when the commit was moved between the scan and this transaction.
    pub divergent: bool,
    /// Writing the commit and rebasing descendants.
    pub write: Duration,
    /// Committing the operation.
    pub commit: Duration,
    /// When the operation ended, as jj recorded it: what R1.16's index
    /// stores, so a row and its rebuild from the log agree.
    pub end_time: SystemTime,
}

impl std::fmt::Debug for SnapshotCommit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SnapshotCommit")
            .field("op_id", &self.op_id)
            .field("commit_id", &self.commit_id)
            .field("change_id", &self.change_id)
            .field("divergent", &self.divergent)
            .finish_non_exhaustive()
    }
}

/// The transaction half of a snapshot: records `plan` on `head` in one
/// operation marked as a snapshot, with `meta`. Runs wherever the
/// repository's head lives; `head` may be newer than the operation the scan
/// started from. A commit that landed since, on `trunk()` or on one of
/// `destinations`, gets the scan as a new change on it.
pub async fn commit_snapshot(
    head: &Arc<ReadonlyRepo>,
    plan: &SnapshotPlan,
    meta: &OpMeta,
    destinations: &Destinations,
) -> Result<SnapshotCommit, SnapshotError> {
    let write_start = Instant::now();
    let store = head.store();
    let name = WorkspaceNameBuf::from(plan.workspace_name.as_str());
    let tree = MergedTree::new(
        Arc::clone(store),
        plan.tree_ids.clone(),
        plan.labels.clone(),
    );
    let mut tx = head.start_transaction();
    tx.set_is_snapshot(true);
    tx.set_workspace_name(&name);
    let current = tx.base_repo().view().get_wc_commit_id(&name).cloned();
    let mut new_parents = match (&plan.recover, &plan.started_on) {
        (Some(parents), _) => Some(parents.clone()),
        (None, Some(started_on)) => Some(vec![started_on.commit.clone()]),
        (None, None) => None,
    };
    // `head` may be newer than the scan: a commit that landed since (a
    // fetch fast-forwarded trunk onto it, a bookmark set by hand) is never
    // rewritten either (#248).
    if new_parents.is_none()
        && revset::immutable_head(head, destinations, &plan.rewrite_of)
            .await
            .map_err(SnapshotError::Immutability)?
            .is_some()
    {
        new_parents = Some(vec![plan.rewrite_of.clone()]);
    }
    let started_on =
        (plan.recover.is_none() && new_parents.is_some()).then(|| plan.rewrite_of.clone());
    let (new_commit, divergent) = if let Some(parents) = &new_parents {
        let parents = parents
            .iter()
            .map(|id| commit_id(head, id))
            .collect::<Result<Vec<_>, _>>()?;
        let commit = tx.repo_mut().new_commit(parents, tree).write().await?;
        (commit, false)
    } else {
        let predecessor = commit_by_hex(head, &plan.rewrite_of).await?;
        let divergent = plan.divergent || current.as_ref() != Some(predecessor.id());
        let commit = tx
            .repo_mut()
            .rewrite_commit(&predecessor)
            .set_tree(tree)
            .write()
            .await?;
        (commit, divergent)
    };
    tx.repo_mut().set_wc_commit(name, new_commit.id().clone())?;
    tx.repo_mut().rebase_descendants().await?;
    let write = write_start.elapsed();

    let commit_start = Instant::now();
    let repo = meta.commit(tx).await?;
    Ok(SnapshotCommit {
        op_id: OperationIdHex::of(repo.op_id()),
        commit_id: CommitIdHex::of(new_commit.id()),
        change_id: ChangeIdHex::of(new_commit.change_id()),
        tree_id: new_commit
            .tree_ids()
            .as_resolved()
            .map(jj_lib::object_id::ObjectId::hex),
        rewrote: new_parents.is_none().then(|| plan.rewrite_of.clone()),
        started_on,
        divergent,
        end_time: super::oplog::system_time(repo.operation().metadata().time.end),
        repo,
        write,
        commit: commit_start.elapsed(),
    })
}

/// `plan` recorded on `moved` instead of its `rewrite_of`: an ancestor's
/// snapshot rebased `rewrite_of` onto `moved`, in the same change, after
/// the scan (#91). The tree is the three-way merge of `moved`'s and the
/// plan's over `rewrite_of`'s, so the scan's edits and the rebase both
/// stay; where they touch the same lines, the commit has jj's conflict and
/// the check-out writes its markers. The plan is then carried
/// ([`SnapshotPlan::carried`]): its commit has files that are not on disk
/// yet, which [`PendingSnapshot::check_out_carried`] writes.
pub async fn onto_moved(
    head: &ReadonlyRepo,
    plan: &SnapshotPlan,
    moved: &CommitIdHex,
) -> Result<SnapshotPlan, SnapshotError> {
    let was = commit_by_hex(head, &plan.rewrite_of).await?;
    let now = commit_by_hex(head, moved).await?;
    let scanned = MergedTree::new(
        Arc::clone(head.store()),
        plan.tree_ids.clone(),
        plan.labels.clone(),
    );
    let merged = MergedTree::merge(Merge::from_vec(vec![
        (now.tree(), format!("{} (rebased)", now.conflict_label())),
        (was.tree(), format!("{} (scanned)", was.conflict_label())),
        (scanned, "working copy".to_owned()),
    ]))
    .await?;
    let (tree_ids, labels) = merged.tree_ids_and_labels();
    Ok(SnapshotPlan {
        workspace_name: plan.workspace_name.clone(),
        rewrite_of: moved.clone(),
        tree_ids: tree_ids.clone(),
        labels: labels.clone(),
        divergent: false,
        recover: None,
        carried: Some(plan.carried.clone().unwrap_or_else(|| ScannedTree {
            tree_ids: plan.tree_ids.clone(),
            labels: plan.labels.clone(),
        })),
        scanned: plan.scanned.clone(),
        started_on: None,
    })
}

/// `id` as a jj commit id of this store's length.
fn commit_id(repo: &ReadonlyRepo, id: &CommitIdHex) -> Result<CommitId, SnapshotError> {
    CommitId::try_from_hex(id.as_str())
        .filter(|commit_id| commit_id.as_bytes().len() == repo.store().commit_id_length())
        .ok_or_else(|| SnapshotError::ExpectedCommitMissing(id.clone()))
}

/// The commit with this id; [`SnapshotError::ExpectedCommitMissing`] if the
/// store has none.
async fn commit_by_hex(repo: &ReadonlyRepo, id: &CommitIdHex) -> Result<Commit, SnapshotError> {
    let commit_id = commit_id(repo, id)?;
    match repo.store().get_commit_async(&commit_id).await {
        Ok(commit) => Ok(commit),
        Err(BackendError::ObjectNotFound { .. }) => {
            Err(SnapshotError::ExpectedCommitMissing(id.clone()))
        }
        Err(error) => Err(error.into()),
    }
}

/// The workspace's working-copy commit in the view of the operation its
/// working copy was last updated at: the commit it last snapshotted, when
/// the caller does not say.
async fn last_own_commit(
    repo: &ReadonlyRepo,
    wc_op: &OperationId,
    name: &WorkspaceName,
) -> Result<Commit, SnapshotError> {
    let operation = repo.loader().load_operation(wc_op).await?;
    let view = operation.view().await?;
    let id = view
        .get_wc_commit_id(name)
        .ok_or_else(|| ReadError::NoWorkingCopyCommit(name.as_str().to_owned()))?;
    Ok(repo
        .store()
        .get_commit_async(id)
        .await
        .map_err(ReadError::from)?)
}

/// How a path differs between two trees.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    /// Absent before, present after.
    Added,
    /// Present in both with different content or type.
    Modified,
    /// Present before, absent after.
    Removed,
}

/// One path that differs between the working-copy commit and its parent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangedPath {
    /// Repository-relative path with `/` separators.
    pub path: String,
    /// How it changed.
    pub kind: ChangeKind,
}

/// Failure to diff two trees.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DiffError {
    /// The working-copy commit could not be read.
    #[error(transparent)]
    Read(#[from] ReadError),
    /// A tree or file could not be read.
    #[error("failed to read a tree")]
    Backend(#[from] BackendError),
}

impl Classify for DiffError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::Read(error) => error.kind(),
            Self::Backend(error) => classify_by_source(error),
        }
    }
}

impl Repo {
    /// Snapshots the working copy into this workspace's working-copy commit
    /// and records an operation marked as a snapshot, following jj-cli's
    /// `snapshot_working_copy`. `description` becomes the operation's
    /// description.
    ///
    /// New files above `snapshot.max-new-file-size` are left untracked and
    /// reported in [`SnapshotOutcome::untracked`]. Files already tracked are
    /// always snapshotted. A stale working copy is handled as
    /// [`Repo::begin_snapshot`] describes; a working copy newer than the
    /// loaded repository is [`SnapshotError::RepoBehind`].
    #[tracing::instrument(skip_all, fields(repo = %self.workspace_root().display()))]
    pub async fn snapshot(&mut self, description: &str) -> Result<SnapshotOutcome, SnapshotError> {
        self.snapshot_unlogged(description)
            .await
            .inspect_err(|error| crate::log_failure!(error))
    }

    /// [`Repo::snapshot`] without its span or failure event, for operations
    /// that snapshot as one of their steps and report failures themselves.
    pub(crate) async fn snapshot_unlogged(
        &mut self,
        description: &str,
    ) -> Result<SnapshotOutcome, SnapshotError> {
        let begun = Instant::now();
        let head = Arc::clone(&self.repo);
        let name = self.workspace_name().to_owned();
        let destinations = Destinations::none();
        let pending = self
            .begin_snapshot(None, None, &IgnoreSources::default(), None, &destinations)
            .await?;
        let scan = pending.scan_time();
        let untracked = pending.untracked().to_vec();
        if !untracked.is_empty() {
            tracing::warn!(
                untracked_count = untracked.len(),
                "new files left untracked"
            );
        }

        if !pending.changed() {
            // Nothing to record, but save the working-copy state anyway, as
            // jj-cli does, so refreshed file metadata is not rescanned.
            let commit_start = Instant::now();
            let op_id = pending.head_op().clone();
            let wc_commit = pending
                .wc_commit()
                .cloned()
                .ok_or(ReadError::NoWorkingCopyCommit(name))?;
            pending.finish(&op_id).await?;
            tracing::debug!(
                op_id = %op_id,
                elapsed_ms = elapsed_ms(begun),
                "working copy unchanged"
            );
            return Ok(SnapshotOutcome {
                changed: false,
                op_id,
                wc_commit,
                untracked,
                stats: SnapshotTiming {
                    scan,
                    write: Duration::ZERO,
                    commit: commit_start.elapsed(),
                },
            });
        }

        let mut pending = pending;
        let plan = pending.plan().clone();
        let meta = OpMeta::new(OpKind::Snapshot, description);
        let committed = commit_snapshot(&head, &plan, &meta, &destinations).await?;
        let finish_start = Instant::now();
        let finished = match plan.carried {
            // The commit has the mover's changes, which are not on disk.
            Some(_) => pending
                .check_out_carried(&committed.repo, &committed.commit_id)
                .await
                .map(drop),
            None => Ok(()),
        };
        let finished = match finished {
            Ok(()) => pending.finish(&committed.op_id).await,
            Err(error) => Err(error),
        };
        // The operation is published once committed. Adopt it even if saving
        // the working-copy state failed, so the next snapshot sees a stale
        // working copy instead of building a sibling operation on the old one.
        self.repo = Arc::clone(&committed.repo);
        finished?;
        tracing::info!(
            op_id = %committed.op_id,
            commit_id = %committed.commit_id,
            elapsed_ms = elapsed_ms(begun),
            "snapshot taken"
        );
        Ok(SnapshotOutcome {
            changed: true,
            op_id: committed.op_id,
            wc_commit: committed.commit_id,
            untracked,
            stats: SnapshotTiming {
                scan,
                write: committed.write,
                commit: committed.commit + finish_start.elapsed(),
            },
        })
    }

    /// Locks the working copy, checks it against the loaded repository, and
    /// scans it. `expected_commit` is the commit the caller last
    /// snapshotted this workspace into; `None` takes it from the view of
    /// the operation the working copy was last updated at.
    ///
    /// The freshness check is jj's `WorkingCopyFreshness::check_stale`,
    /// with Reef's policy for each answer (ADR 0018):
    ///
    /// - fresh: plan a rewrite of the view's working-copy commit;
    /// - the working copy is newer than the loaded repository, or a sibling
    ///   of it: [`SnapshotError::RepoBehind`]; reload at head and retry;
    /// - stale (another operation rewrote the working-copy commit) with
    ///   files that already match the rewritten commit, or with no edits
    ///   since the last update and a view's commit that came from the
    ///   commit it last snapshotted (`expected_commit`, or the one at the
    ///   working copy's operation), read from the operation log (#344, ADR
    ///   0087):
    ///   check it out on disk
    ///   ([`PendingSnapshot::adopted`]); nothing to commit;
    /// - stale with edits, and Reef moved the working-copy commit from
    ///   `expected_commit` to the view's ([`moved_by_reef`]): plan a rewrite of
    ///   the view's commit with the three-way merge of its tree and the
    ///   scanned one over `expected_commit`'s tree, or over `unfinished`'s
    ///   when the move includes that commit ([`SnapshotPlan::carried`]),
    ///   or, when the merge is the view's tree, check it out as above (ADR
    ///   0039, ADR 0084);
    /// - stale otherwise: plan a rewrite of `expected_commit` instead,
    ///   which makes the change divergent ([`SnapshotPlan::divergent`]) and
    ///   leaves the files on disk as they are;
    /// - no working-copy commit in the view (the workspace was forgotten):
    ///   plan a new commit on `expected_commit`'s parents
    ///   ([`SnapshotPlan::recover`]).
    ///
    /// `prefixes`, workspace-relative paths, narrows the scan to them and
    /// everything under them when the working copy is fresh and the view has
    /// its working-copy commit (see the module docs); `None` scans
    /// everything. A path that cannot be narrowed to (the root, `..`, not
    /// UTF-8, or on macOS one whose spelling on disk cannot be read) scans
    /// everything. Pass prefixes only for a working copy loaded with the
    /// repository's own settings, without Watchman.
    ///
    /// A working-copy commit that has landed, on `trunk()` or on one of
    /// `destinations` ([`revset::immutable_head`]), is never rewritten: the
    /// scan is planned as a new change on it.
    #[allow(
        clippy::too_many_lines,
        reason = "one match over ADR 0018's arms; the carried arm (ADR 0039) tipped it over"
    )]
    pub async fn begin_snapshot(
        &mut self,
        expected_commit: Option<&CommitIdHex>,
        unfinished: Option<&Unfinished>,
        extra: &IgnoreSources<'_>,
        prefixes: Option<&[PathBuf]>,
        destinations: &Destinations,
    ) -> Result<PendingSnapshot<'_>, SnapshotError> {
        let max_new_file_size = max_new_file_size(self.workspace.settings())?;
        let base_ignores = self.ignores(extra)?;
        let root = self.workspace_root().to_owned();
        let repo = Arc::clone(&self.repo);
        let name = self.workspace.workspace_name().to_owned();
        let head_op = OperationIdHex::of(repo.op_id());
        let narrow = match prefixes {
            Some(prefixes) => self.narrow_to(prefixes)?,
            None => None,
        };

        let start = Instant::now();
        let mut locked = self.workspace.start_working_copy_mutation().await?;
        super::repo::reread_packs(repo.store()).await?;
        let mut load = start.elapsed();
        let view_wc = match repo.view().get_wc_commit_id(&name) {
            Some(id) => Some(
                repo.store()
                    .get_commit_async(id)
                    .await
                    .map_err(ReadError::from)?,
            ),
            None => None,
        };
        // Without a working-copy commit in the view the check still
        // classifies the two operations; the commit only feeds its tree
        // comparison, which then does not matter (every non-behind answer
        // recovers).
        let probe = view_wc
            .clone()
            .unwrap_or_else(|| repo.store().root_commit());
        let wc_op = locked.locked_wc().old_operation_id().clone();
        let stale = is_stale(&mut locked, &probe, &repo, &head_op).await?;

        let old_tree = locked.locked_wc().old_tree().clone();
        let options = SnapshotOptions {
            base_ignores,
            progress: None,
            start_tracking_matcher: &EverythingMatcher,
            force_tracking_matcher: &NothingMatcher,
            max_new_file_size,
        };
        // Stale or forgotten working copies adopt, diverge, or recover from
        // a full scan.
        let full_reason = match (&prefixes, &narrow) {
            (None, _) => Some(FullScanReason::NotAsked),
            (Some(_), None) => Some(FullScanReason::NotNarrowable),
            (Some(_), Some(_)) if stale => Some(FullScanReason::Stale),
            (Some(_), Some(_)) if view_wc.is_none() => Some(FullScanReason::NoWorkingCopyCommit),
            (Some(_), Some(_)) => None,
        };
        let narrow = narrow.filter(|_| full_reason.is_none());
        let (new_tree, stats, walk, narrowed) = scan(&mut locked, narrow, &repo, &options).await?;
        load += narrowed
            .as_ref()
            .map_or(Duration::ZERO, |narrowed| narrowed.load);
        let untracked = untracked(stats.untracked_paths);
        // What the locked working copy holds, and what its check-outs
        // diff from.
        let scanned = new_tree;
        let reread = match &view_wc {
            Some(wc) if stale => reread(&scanned, wc).await?,
            _ => None,
        };
        let new_tree = reread
            .as_ref()
            .map_or_else(|| scanned.clone(), |reread| reread.tree.clone());
        let read_back_scan = reread.as_ref().map(|_| {
            let (tree_ids, labels) = scanned.tree_ids_and_labels();
            ScannedTree {
                tree_ids: tree_ids.clone(),
                labels: labels.clone(),
            }
        });
        let (tree_ids, labels) = new_tree.tree_ids_and_labels();
        let (mut tree_ids, mut labels) = (tree_ids.clone(), labels.clone());
        let mut carried = None;
        let mut stamps = Vec::new();

        let own_last = async || match expected_commit {
            Some(id) => commit_by_hex(&repo, id).await,
            None => last_own_commit(&repo, &wc_op, &name).await,
        };
        let mut adopted = false;
        let mut updated_files = 0;
        let (rewrite_of, changed, mut divergent, mut recover) = match &view_wc {
            None => {
                let last = own_last().await?;
                let parents = last.parent_ids().iter().map(CommitIdHex::of).collect();
                (CommitIdHex::of(last.id()), true, false, Some(parents))
            }
            Some(wc) if !stale => {
                let changed = new_tree.tree_ids_and_labels() != wc.tree().tree_ids_and_labels();
                (CommitIdHex::of(wc.id()), changed, false, None)
            }
            Some(wc) if new_tree.tree_ids_and_labels() == wc.tree().tree_ids_and_labels() => {
                // A working copy whose state was not saved after its own
                // snapshot was committed, or after a check-out (a failed
                // finish, a crash): the files already are the commit's.
                // `finish` records a read-back.
                if reread.is_none() {
                    updated_files = check_out(&mut locked, wc).await?;
                }
                adopted = true;
                (CommitIdHex::of(wc.id()), false, false, None)
            }
            Some(wc) => {
                let last = own_last().await?;
                let merged = if new_tree.tree_ids_and_labels() == old_tree.tree_ids_and_labels() {
                    // With no edits, nothing of the workspace's own is lost
                    // by following a rewrite of the commit it last
                    // snapshotted. A commit made from an older one would
                    // take that snapshot's files off disk (#344): diverge.
                    came_from(&repo, &name, last.id()).await?.then(|| wc.tree())
                } else {
                    let checked_out = reread.as_ref().map(|reread| &reread.checked_out);
                    carried_tree(
                        &repo,
                        &name,
                        (wc, &last),
                        unfinished,
                        (&new_tree, &scanned, checked_out),
                    )
                    .await?
                };
                match merged {
                    Some(merged) if merged.tree_ids() == wc.tree_ids() => {
                        // The edits, if any, were already the commit's.
                        if reread.is_none() {
                            updated_files = check_out(&mut locked, wc).await?;
                        }
                        adopted = true;
                        (CommitIdHex::of(wc.id()), false, false, None)
                    }
                    Some(merged) => {
                        stamps = overwritten(&root, &scanned, &merged).await?;
                        carried = Some(ScannedTree { tree_ids, labels });
                        let (merged_ids, merged_labels) = merged.tree_ids_and_labels();
                        (tree_ids, labels) = (merged_ids.clone(), merged_labels.clone());
                        (CommitIdHex::of(wc.id()), true, false, None)
                    }
                    None => {
                        let divergent = last.id() != wc.id();
                        (CommitIdHex::of(last.id()), true, divergent, None)
                    }
                }
            }
        };
        // A carried snapshot checks its commit out itself.
        let read_back = match (reread, &view_wc) {
            (Some(reread), Some(wc)) if carried.is_none() => {
                // An adopt's commit is the view's, whose tree a merge can
                // equal where the tree read back does not.
                let commits_reread =
                    changed || new_tree.tree_ids_and_labels() == wc.tree().tree_ids_and_labels();
                let record = if commits_reread
                    && reread.shortest_markers
                    && scanned.tree_ids().is_resolved()
                    && old_tree.tree_ids().is_resolved()
                {
                    Record::Reset
                } else {
                    let paths: Vec<RepoPathBuf> = reread.checked_out.into_keys().collect();
                    stamps = conflicted(&root, &scanned).await?;
                    let overwritten = if changed {
                        overwritten_not_read_back(&root, &scanned, &new_tree, &paths).await?
                    } else {
                        let view = wc.tree();
                        overwritten_not_read_back(&root, &scanned, &view, &paths).await?
                    };
                    stamps.extend(overwritten);
                    Record::CheckOut(paths)
                };
                Some(ReadBack {
                    repo: Arc::clone(&repo),
                    name: name.clone(),
                    record,
                })
            }
            _ => None,
        };
        // Never rewrite a commit that has landed (issue #248): record the
        // scan as a new change on it instead, as the jj CLI does when a
        // working-copy commit becomes immutable. Recovering from one builds
        // on it rather than beside it.
        let mut started_on = None;
        if changed
            && let Some(head) = revset::immutable_head(&repo, destinations, &rewrite_of)
                .await
                .map_err(SnapshotError::Immutability)?
        {
            if recover.is_some() {
                recover = Some(vec![rewrite_of.clone()]);
            } else {
                divergent = false;
                started_on = Some(StartedOn {
                    commit: rewrite_of.clone(),
                    head,
                });
            }
        }
        Ok(PendingSnapshot {
            locked,
            plan: SnapshotPlan {
                workspace_name: name.as_str().to_owned(),
                rewrite_of,
                tree_ids,
                labels,
                divergent,
                recover,
                carried,
                scanned: read_back_scan,
                started_on,
            },
            changed,
            adopted,
            head_op,
            wc_commit: view_wc.as_ref().map(|wc| CommitIdHex::of(wc.id())),
            wc_change: view_wc.as_ref().map(|wc| ChangeIdHex::of(wc.change_id())),
            untracked,
            scan: start.elapsed(),
            load,
            walk,
            updated_files,
            narrowed,
            full_reason,
            checked_out: false,
            stamps,
            scanned,
            root,
            read_back,
        })
    }

    /// How to load the tree state for a scan narrowed to `prefixes`; `None`
    /// to scan everything (see [`Repo::begin_snapshot`]).
    fn narrow_to(&self, prefixes: &[PathBuf]) -> Result<Option<NarrowedLoad>, SnapshotError> {
        let Some(local) = self
            .workspace
            .working_copy()
            .downcast_ref::<LocalWorkingCopy>()
        else {
            return Ok(None);
        };
        let root = self.workspace_root().to_owned();
        let Some(changed_files) = monitor_paths(&root, prefixes) else {
            return Ok(None);
        };
        let mut settings = TreeStateSettings::try_from_user_settings(self.workspace.settings())
            .map_err(|error| WorkingCopyStateError {
                message: "Failed to read the tree state settings".to_owned(),
                err: error.into(),
            })?;
        settings.fsmonitor_settings = FsmonitorSettings::Test { changed_files };
        Ok(Some(NarrowedLoad {
            root,
            state_path: local.state_path().to_owned(),
            settings,
        }))
    }

    /// The tree this workspace's working copy recorded last, read from its
    /// state on disk. The in-memory working copy keeps the tree it was
    /// locked with, which a narrowed snapshot does not update (see the
    /// module docs).
    pub(crate) fn recorded_tree(&self) -> Result<MergedTree, WorkingCopyStateError> {
        let wc = self.workspace.working_copy();
        let state_path = wc
            .downcast_ref::<LocalWorkingCopy>()
            .map(LocalWorkingCopy::state_path)
            // A missing tree state would be created by the load, unlocked.
            .filter(|path| path.join("tree_state").is_file());
        let Some(state_path) = state_path else {
            return Ok(wc.tree()?.clone());
        };
        let wrap =
            |message: &str, err: Box<dyn std::error::Error + Send + Sync>| WorkingCopyStateError {
                message: message.to_owned(),
                err,
            };
        let settings = TreeStateSettings::try_from_user_settings(self.workspace.settings())
            .map_err(|error| wrap("Failed to read the tree state settings", error.into()))?;
        let tree_state = TreeState::load(
            Arc::clone(self.repo.store()),
            self.workspace_root().to_owned(),
            state_path.to_owned(),
            &settings,
        )
        .map_err(|error| wrap("Failed to read working copy state", error.into()))?;
        Ok(tree_state.current_tree().clone())
    }

    /// Paths that differ between the working-copy commit and its parent, in
    /// path order. Reflects the last snapshot, not the files on disk.
    #[tracing::instrument(skip_all, fields(repo = %self.workspace_root().display()))]
    pub async fn changed_paths_in_wc(&self) -> Result<Vec<ChangedPath>, DiffError> {
        self.changed_paths_in_wc_unlogged()
            .await
            .inspect_err(|error| crate::log_failure!(error))
    }

    async fn changed_paths_in_wc_unlogged(&self) -> Result<Vec<ChangedPath>, DiffError> {
        let wc_commit = self.wc_commit()?;
        let parent_tree = wc_commit.parent_tree(self.repo.index()).await?;
        let wc_tree = wc_commit.tree();
        let mut diff = parent_tree.diff(&wc_tree, &EverythingMatcher);
        let mut changed = Vec::new();
        while let Some(entry) = diff.next().await {
            let values = entry.values?;
            let kind = if values.before.is_absent() {
                ChangeKind::Added
            } else if values.after.is_absent() {
                ChangeKind::Removed
            } else {
                ChangeKind::Modified
            };
            changed.push(ChangedPath {
                path: entry.path.as_internal_file_string().to_owned(),
                kind,
            });
        }
        Ok(changed)
    }
}

/// Walks the working copy: narrowed through its own load of the tree state
/// when `narrow` says how, else through the locked working copy. Returns
/// the scanned tree, jj's stats, the walk's time, and the narrowed load.
async fn scan(
    locked: &mut LockedWorkspace<'_>,
    narrow: Option<NarrowedLoad>,
    repo: &ReadonlyRepo,
    options: &SnapshotOptions<'_>,
) -> Result<(MergedTree, SnapshotStats, Duration, Option<Narrowed>), SnapshotError> {
    let Some(narrow) = narrow else {
        let walk_start = Instant::now();
        let (new_tree, stats) = locked.locked_wc().snapshot(options).await?;
        return Ok((new_tree, stats, walk_start.elapsed(), None));
    };
    let load_start = Instant::now();
    let mut tree_state = TreeState::load(
        Arc::clone(repo.store()),
        narrow.root,
        narrow.state_path,
        &narrow.settings,
    )?;
    let load = load_start.elapsed();
    let walk_start = Instant::now();
    let (dirty, stats) = tree_state.snapshot(options).await?;
    let walk = walk_start.elapsed();
    let new_tree = tree_state.current_tree().clone();
    let narrowed = Narrowed {
        tree_state,
        dirty,
        load,
    };
    Ok((new_tree, stats, walk, Some(narrowed)))
}

/// Checks `commit` out in the locked working copy; returns the files it
/// updated, added, or removed.
async fn check_out(
    locked: &mut LockedWorkspace<'_>,
    commit: &Commit,
) -> Result<u32, CheckoutError> {
    let stats = locked.locked_wc().check_out(commit).await?;
    Ok(stats.updated_files + stats.added_files + stats.removed_files)
}

/// A carried snapshot's tree, when Reef moved the working copy from `last`,
/// the commit it was checked out from, to `wc`, the view's commit
/// ([`followed`]): the merge of `wc`'s tree and the scanned `disk` over
/// `last`'s tree, or over `unfinished`'s when the move includes its commit
/// (ADR 0039). At each path a check-out of `wc` wrote ([`reread`]), the
/// edits are measured from `wc`'s value instead. `raw` is the scan before
/// that read-back. `None` otherwise, and when `wc` is `last`.
async fn carried_tree(
    repo: &ReadonlyRepo,
    name: &WorkspaceName,
    (wc, last): (&Commit, &Commit),
    unfinished: Option<&Unfinished>,
    (disk, raw, checked_out): (
        &MergedTree,
        &MergedTree,
        Option<&BTreeMap<RepoPathBuf, MergedTreeValue>>,
    ),
) -> Result<Option<MergedTree>, SnapshotError> {
    if wc.id() == last.id() {
        return Ok(None);
    }
    let Some(followed) = followed(repo, name, last.id(), unfinished).await? else {
        return Ok(None);
    };
    let base = match followed.base {
        Some(base) => {
            let base = MergedTree::new(Arc::clone(repo.store()), base.tree_ids, base.labels);
            match unfinished {
                Some(unfinished) => read_back_base(repo, base, unfinished, raw).await?,
                None => base,
            }
        }
        None => last.tree(),
    };
    let base = match checked_out {
        Some(checked_out) => overlay(&base, &wc.tree(), checked_out.clone())
            .await?
            .unwrap_or(base),
        None => base,
    };
    let merged = MergedTree::merge(Merge::from_vec(vec![
        (wc.tree(), format!("{} (rewritten)", wc.conflict_label())),
        (base, format!("{} (snapshotted)", last.conflict_label())),
        (disk.clone(), "working copy".to_owned()),
    ]))
    .await?;
    Ok(Some(merged))
}

/// `base`, the tree a failed snapshot read back, with each path that snapshot
/// read back set to the current scan's value when the file on disk is
/// unchanged since: the disk still holds the conflict as markers, so the base
/// and the scan agree instead of the markers reading as an edit of the
/// conflict (issue #574). A file the workspace changed keeps the read-back
/// value as its base.
async fn read_back_base(
    repo: &ReadonlyRepo,
    base: MergedTree,
    unfinished: &Unfinished,
    raw: &MergedTree,
) -> Result<MergedTree, BackendError> {
    let store = repo.store();
    let scanned = MergedTree::new(
        Arc::clone(store),
        unfinished.scanned.tree_ids.clone(),
        unfinished.scanned.labels.clone(),
    );
    let read_back = MergedTree::new(
        Arc::clone(store),
        unfinished.disk.tree_ids.clone(),
        unfinished.disk.labels.clone(),
    );
    let mut diff = scanned.diff(&read_back, &EverythingMatcher);
    let mut overrides = Vec::new();
    while let Some(entry) = diff.next().await {
        entry.values?;
        let now = raw.path_value(&entry.path).await?;
        if now == scanned.path_value(&entry.path).await?
            && let Some(resolved) = now.as_resolved()
        {
            overrides.push((entry.path, resolved.clone()));
        }
    }
    if overrides.is_empty() {
        return Ok(base);
    }
    let mut builder = MergedTreeBuilder::new(base);
    for (path, value) in overrides {
        builder.set_or_remove(path, value);
    }
    builder.write_tree().await
}

/// The most operations since a commit that [`followed`] judges.
const FOLLOW_LIMIT: usize = 1024;

/// What [`followed`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Followed {
    /// The tree to measure the workspace's edits from, when the move
    /// includes the [`Unfinished`] commit; `None` for `from`'s tree.
    base: Option<ScannedTree>,
}

/// Whether Reef moved workspace `name`'s working-copy commit from `from`
/// to the commit `repo`'s view has for it, so that edits made on `from`
/// belong on that commit (ADR 0039, ADR 0084). Read from the operation
/// log: every operation since `from` ([`Walk::moves`]) that moved the
/// commit must be one Reef wrote, and must have kept the workspace on its
/// change, or put it on a new empty change on it (a landing, ADR 0071);
/// and those moves must lead from `from` to the view's commit. The shape of
/// the log does not matter: operations that ran beside each other, and the
/// merges of their heads, are read like any others. These moves do not
/// count, and give `None`, ADR 0018's divergence:
///
/// - another jj client's operation, whichever commit a merge then kept;
/// - Reef's import of git refs that did not record the move as a rewrite
///   of the commit it left (#368), or rebased the workspace's commit off
///   a commit below that is hidden and that it did not rewrite into the
///   new parent (#380, [`rewrote`]);
/// - a merge of operation heads that left the workspace on a commit none
///   of the heads had (it rebased the commit over another client's
///   rewrite): no move leads to that commit;
/// - another workspace's snapshot of the same change (ADR 0018);
/// - this workspace's own snapshot, other than `unfinished`'s (a crash
///   between its commit and its row), or `unfinished`'s under a later undo;
/// - a move with more than [`FOLLOW_LIMIT`] operations since `from`, or
///   further back than the operations the store still has.
async fn followed(
    repo: &ReadonlyRepo,
    name: &WorkspaceName,
    from: &CommitId,
    unfinished: Option<&Unfinished>,
) -> Result<Option<Followed>, SnapshotError> {
    let walk = Walk {
        repo,
        name,
        from,
        unfinished,
        limit: Some(FOLLOW_LIMIT),
    };
    let Some(Since { ops, mut moves }) = walk.moves().await? else {
        return Ok(None);
    };
    // A merge's rebase is no move of Reef's: no carry leads through it.
    moves.retain(|step| !step.merged);
    let mut trail = Trail::default();
    for step in &moves {
        if !walk.reefs_move(step, &mut trail).await? {
            return Ok(None);
        }
    }
    let led = leads(&ops, &moves, from, repo.view().get_wc_commit_id(name));
    Ok(led.then_some(Followed { base: trail.base }))
}

/// Whether `moves` lead from `from` to `to` through `ops`, the operations
/// since `from` in [`Walk::moves`]' order: each move starts at `from` or at
/// a commit that a move in its own operation's history reached. A move on
/// another branch of the operation graph does not count, whatever the
/// order puts first: the operation never saw it (#357).
fn leads(ops: &[Operation], moves: &[Move], from: &CommitId, to: Option<&CommitId>) -> bool {
    let mut by_op: HashMap<&OperationId, Vec<&Move>> = HashMap::new();
    for step in moves {
        by_op.entry(step.op.id()).or_default().push(step);
    }
    // Each operation's child that the loop below reaches last: the first in
    // `ops`. It takes the operation's set, so a run of moves grows one set.
    let mut last = HashMap::new();
    for op in ops {
        for parent in op.parent_ids() {
            last.entry(parent).or_insert(op.id());
        }
    }
    // The commits reached by each operation's end, until its last child.
    // One before `from` reached `from` only.
    let before = Rc::new(HashSet::from([from]));
    let mut reached: HashMap<&OperationId, Rc<HashSet<&CommitId>>> = HashMap::new();
    for op in ops.iter().rev() {
        let mut here: Option<Rc<HashSet<&CommitId>>> = None;
        for parent in op.parent_ids() {
            let theirs = if last.get(parent) == Some(&op.id()) {
                reached.remove(parent)
            } else {
                reached.get(parent).cloned()
            };
            let theirs = theirs.unwrap_or_else(|| Rc::clone(&before));
            match &mut here {
                None => here = Some(theirs),
                Some(here) if !Rc::ptr_eq(here, &theirs) => {
                    Rc::make_mut(here).extend(theirs.iter().copied());
                }
                Some(_) => {}
            }
        }
        let mut here = here.unwrap_or_else(|| Rc::clone(&before));
        let steps = by_op.get(op.id()).into_iter().flatten();
        let now: Vec<&CommitId> = steps
            .filter(|step| here.contains(&step.was))
            .map(|step| &step.now)
            .collect();
        if !now.is_empty() {
            Rc::make_mut(&mut here).extend(now);
        }
        reached.insert(op.id(), here);
    }
    let head = ops.first().map_or(&before, |head| &reached[head.id()]);
    to.is_some_and(|to| head.contains(to))
}

/// Whether the commit `repo`'s view has for workspace `name` came from
/// `from`, the commit the workspace last snapshotted (#344): the operations
/// since `from` moved the workspace there from `from` ([`leads`]). A move
/// another jj client wrote, Reef's import of git refs, or a merge of
/// operation heads counts only when [`rewrote`] finds it a decision about
/// the commit it started at, reading the move's own operation and, for a
/// merge, the heads it merged ([`recorders`]).
/// Checking the commit out then follows a decision someone made about
/// `from`: an operation that had `from` rewrote it (and may have dropped
/// files, as `jj restore` does), or Reef moved the workspace off it on
/// purpose (an undo, an abandon, `reef move`).
///
/// False for another client's `jj undo`, `jj op restore`, `jj op revert`
/// or `jj abandon` of `from` (#357), and for an import of git refs that
/// abandoned `from` because git no longer reaches it (#368): each puts the
/// workspace on a commit made from nothing of `from`'s, and checking it
/// out would take `from`'s files off disk.
///
/// False for the rebase jj gives a workspace stacked above such a move:
/// another client's abandon, revert or `jj rebase -r` of the change below,
/// an import that abandoned it because git no longer reaches it (#381),
/// and an import of a branch moved back to an earlier commit of it (#380),
/// whether the operation that rebased `from` made that move itself or
/// merged a head that made it. The rebase is made from `from`, but nobody
/// decided anything about `from`, and checking it out would take the
/// change below's files off disk. False too for a reorder of the stack,
/// whichever change moved: both directions write the same commits and
/// predecessor records ([`rewrote`]).
///
/// False for a commit another jj client made from an older commit, having
/// loaded the head before `from` was written, that the merge of its
/// operation head with Reef's kept. jj keeps, for a workspace both heads
/// moved, the commit of the head stamped earlier, so a client whose clock
/// is behind wins. False too when the walk cannot tell: the store no
/// longer has an operation it needs, or the workspace was forgotten and
/// added again since `from` ([`Walk::moves`]).
async fn came_from(
    repo: &ReadonlyRepo,
    name: &WorkspaceName,
    from: &CommitId,
) -> Result<bool, SnapshotError> {
    // No limit: another client's move queues no follow, so a busy
    // repository can write any number of operations before this snapshot,
    // and `read_back` has read them all by the time a limit would count.
    let walk = Walk {
        repo,
        name,
        from,
        unfinished: None,
        limit: None,
    };
    let Some(Since { ops, moves }) = walk.moves().await? else {
        return Ok(false);
    };
    let mut counted = Vec::with_capacity(moves.len());
    for step in moves {
        let counts = reef_decided(&step.op)
            || rewrote(repo, &recorders(&ops, &step), &step.was, &step.now).await?;
        if counts {
            counted.push(step);
        }
    }
    Ok(leads(
        &ops,
        &counted,
        from,
        repo.view().get_wc_commit_id(name),
    ))
}

/// Whether Reef wrote `op` ([`super::oplog::classify`]), other than an
/// import of git refs.
fn reef_decided(op: &Operation) -> bool {
    let class = super::oplog::classify(&super::oplog::entry(op));
    class
        .kind
        .is_some_and(|kind| !matches!(kind, OpKind::External | OpKind::ImportRefs))
}

/// The operations since a commit ([`Walk::moves`]), and the moves among
/// them.
struct Since {
    /// Each before every operation in its history: the head first.
    ops: Vec<Operation>,
    /// In the order of `ops`.
    moves: Vec<Move>,
}

/// An operation that moved the workspace's commit.
struct Move {
    op: Operation,
    was: CommitId,
    now: CommitId,
    /// A merge of operation heads, whose rebase made `now`, a commit none
    /// of the heads had, from `was`.
    merged: bool,
}

/// What the moves ordered before the one [`Walk::reefs_move`] judges
/// included ([`Walk::moves`]): the moves it is in the history of, and any
/// beside it.
#[derive(Clone, Debug, Default)]
struct Trail {
    /// The tree the workspace's [`Unfinished`] snapshot scanned, once that
    /// snapshot was among them.
    base: Option<ScannedTree>,
    /// An undo was among them.
    undone: bool,
}

/// [`followed`]'s question.
struct Walk<'a> {
    repo: &'a ReadonlyRepo,
    name: &'a WorkspaceName,
    from: &'a CommitId,
    unfinished: Option<&'a Unfinished>,
    /// The most operations since `from` it judges; `None` for no bound.
    limit: Option<usize>,
}

/// An operation the store no longer has reads as `None`.
fn kept<T>(read: Result<T, OpStoreError>) -> Result<Option<T>, OpStoreError> {
    match read {
        Ok(read) => Ok(Some(read)),
        Err(OpStoreError::ObjectNotFound { .. }) => Ok(None),
        Err(error) => Err(error),
    }
}

/// The workspace's commit in the views read, by operation.
struct Commits<'a> {
    name: &'a WorkspaceName,
    read: HashMap<OperationId, Option<CommitId>>,
}

impl Commits<'_> {
    async fn at(&mut self, op: &Operation) -> Result<Option<CommitId>, SnapshotError> {
        if let Some(commit) = self.read.get(op.id()) {
            return Ok(commit.clone());
        }
        let commit = op.view().await?.get_wc_commit_id(self.name).cloned();
        self.read.insert(op.id().clone(), commit.clone());
        Ok(commit)
    }
}

/// The part of the operation log [`Walk::read_back`] has read: a graph,
/// from the head down.
#[derive(Default)]
struct Log {
    /// The operations loaded: those read, and those waiting.
    ops: HashMap<OperationId, Operation>,
    /// Read: their parents are loaded, or lost.
    read: HashSet<OperationId>,
    /// Loaded and not read yet.
    waiting: Vec<OperationId>,
    /// Parents of operations read that the store no longer has.
    lost: HashSet<OperationId>,
    /// Known to be before `from`: an operation whose view has `from`, or
    /// one in the history of an operation known to be before.
    before: HashSet<OperationId>,
}

impl Log {
    /// Loads `id` to wait for its read, unless the log has it.
    async fn load(&mut self, repo: &ReadonlyRepo, id: &OperationId) -> Result<(), OpStoreError> {
        if self.ops.contains_key(id) || self.lost.contains(id) {
            return Ok(());
        }
        match kept(repo.loader().load_operation(id).await)? {
            Some(op) => {
                self.ops.insert(id.clone(), op);
                self.waiting.push(id.clone());
            }
            None => {
                self.lost.insert(id.clone());
            }
        }
        Ok(())
    }

    /// Records that `op`, which was read, is before `from`: so is its
    /// history, as far as it was read.
    fn is_before(&mut self, op: &OperationId) {
        self.before.insert(op.clone());
        let mut found = vec![op.clone()];
        while let Some(id) = found.pop() {
            for parent in self.ops[&id].parent_ids() {
                if self.before.insert(parent.clone()) && self.read.contains(parent) {
                    found.push(parent.clone());
                }
            }
        }
    }

    /// Where in `waiting` the operation with the latest end time is, of
    /// those known to be before `from`, or of the others.
    fn latest(&self, before: bool) -> Option<usize> {
        let end = |at: &usize| {
            let id = &self.waiting[*at];
            (self.ops[id].metadata().time.end, id)
        };
        (0..self.waiting.len())
            .filter(|at| self.before.contains(&self.waiting[*at]) == before)
            .max_by_key(end)
    }

    /// The operations read that are not known to be before `from`.
    fn since(&self) -> impl Iterator<Item = &OperationId> {
        self.read.iter().filter(|id| !self.before.contains(*id))
    }

    /// Whether no operation of [`Log::since`] can turn out to be before
    /// `from`. One could only be in the history of an operation not read
    /// yet. So every such operation, or one the store lost, must be known
    /// to be before `from`, and must be in the history of each operation
    /// of `since`: nothing is in its own history. That is checked for the
    /// lowest of `since`, those with no parent in it; the history of the
    /// others includes theirs.
    fn settled(&self) -> bool {
        let unread = || self.waiting.iter().chain(&self.lost);
        let before = |id: &OperationId| self.before.contains(id);
        unread().all(before)
            && self
                .since()
                .filter(|id| self.ops[*id].parent_ids().iter().all(before))
                .all(|lowest| {
                    let history = self.history(lowest);
                    unread().all(|id| history.contains(id))
                })
    }

    /// The history of `of`, as far as it was read.
    fn history<'a>(&'a self, of: &'a OperationId) -> HashSet<&'a OperationId> {
        let mut history = HashSet::new();
        let mut found = vec![of];
        while let Some(id) = found.pop() {
            if !self.read.contains(id) {
                continue;
            }
            for parent in self.ops[id].parent_ids() {
                if history.insert(parent) {
                    found.push(parent);
                }
            }
        }
        history
    }

    /// The operations of [`Log::since`], each before every operation in
    /// its history, in an order the graph alone decides. `head` is the one
    /// that is in no other's history: each of the others is a parent of
    /// one of them, since a parent of an operation before `from` is before
    /// it too. `None` if one is left out all the same.
    fn since_in_order(&self, head: &OperationId) -> Option<Vec<&Operation>> {
        let since: HashSet<&OperationId> = self.since().collect();
        let parents = |id: &OperationId| {
            let parents = self.ops[id].parent_ids().iter();
            parents.filter(|parent| since.contains(parent))
        };
        let mut children: HashMap<&OperationId, usize> = HashMap::new();
        for parent in since.iter().flat_map(|id| parents(id)) {
            *children.entry(parent).or_default() += 1;
        }
        let mut ready: Vec<&OperationId> = since.get(head).copied().into_iter().collect();
        let mut ordered = Vec::new();
        while let Some(id) = ready.pop() {
            ordered.push(&self.ops[id]);
            for parent in parents(id) {
                let left = children.entry(parent).or_default();
                *left -= 1;
                if *left == 0 {
                    ready.push(parent);
                }
            }
        }
        (ordered.len() == since.len()).then_some(ordered)
    }
}

/// The moves of `op`, a merge of operation heads. Keeping one head's commit
/// for the workspace is no move: that head's own operations moved it, and
/// [`leads`] checks that they lead to the commit kept. A commit none of the
/// heads had is one the merge's rebase made, from the predecessors jj
/// recorded for it in `op`. A merge of three heads or more rebases after
/// each head it merges in, so a predecessor can be a commit `op` wrote
/// itself and rebased again: the move is from that commit's predecessors.
///
/// The merge's rebase counts only when a head agrees with it: a parent
/// operation has a commit for the workspace, not one the merge made `now`
/// from, whose parents are the same changes as `now`'s. A three-way merge
/// builds parents no head has, so the changes are compared, not the commit
/// ids; jj-lib pairs the commits a merge rebases by change id
/// (`record_rewrites`), while a head made its own pairing, so a `jj split`
/// or a `jj rebase -r` of the change below from a head loaded before the
/// workspace's last snapshot puts `now` where the head did not (ADR 0117).
async fn merged(
    repo: &ReadonlyRepo,
    op: &Operation,
    log: &Log,
    commits: &mut Commits<'_>,
) -> Result<Vec<Move>, SnapshotError> {
    let Some(now) = commits.at(op).await? else {
        return Ok(Vec::new());
    };
    let mut heads = Vec::with_capacity(op.parent_ids().len());
    for parent in op.parent_ids() {
        let Some(parent) = log.ops.get(parent) else {
            return Ok(Vec::new());
        };
        if commits.at(parent).await?.as_ref() == Some(&now) {
            return Ok(Vec::new());
        }
        heads.push(parent);
    }
    let from = origins(op, &now);
    if from.is_empty() {
        return Ok(Vec::new());
    }
    let Some(now_parents) = parent_changes(repo, &now).await? else {
        return Ok(Vec::new());
    };
    let mut agrees = false;
    for head in heads {
        let Some(head) = commits.at(head).await? else {
            continue;
        };
        if from.contains(&head) {
            continue;
        }
        if parent_changes(repo, &head).await? == Some(now_parents.clone()) {
            agrees = true;
            break;
        }
    }
    if !agrees {
        return Ok(Vec::new());
    }
    let moves = from.into_iter().map(|was| Move {
        op: op.clone(),
        was,
        now: now.clone(),
        merged: true,
    });
    Ok(moves.collect())
}

/// `commit`'s parents' change ids, sorted: a merge parent of one change is
/// listed twice. `None` when the store has no such commit, which never
/// agrees with anything ([`merged`]); any other failure to read one is the
/// snapshot's.
async fn parent_changes(
    repo: &ReadonlyRepo,
    commit: &CommitId,
) -> Result<Option<Vec<ChangeId>>, SnapshotError> {
    let store = repo.store();
    let commit = match store.get_commit_async(commit).await {
        Ok(commit) => commit,
        Err(BackendError::ObjectNotFound { .. }) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut changes = Vec::with_capacity(commit.parent_ids().len());
    for parent in commit.parent_ids() {
        changes.push(match store.get_commit_async(parent).await {
            Ok(parent) => parent.change_id().clone(),
            Err(BackendError::ObjectNotFound { .. }) => return Ok(None),
            Err(error) => return Err(error.into()),
        });
    }
    changes.sort();
    Ok(Some(changes))
}

/// The commits `op` made `now` from: the predecessors jj recorded for it in
/// `op`, and for a commit `op` wrote and rewrote again into `now`, that
/// commit's. Empty when `op` did not write `now` as a rewrite: an undo, an
/// operation restore, or a new commit.
fn origins(op: &Operation, now: &CommitId) -> HashSet<CommitId> {
    let mut found = op.predecessors_for_commit(now).unwrap_or_default().to_vec();
    let (mut seen, mut origins) = (HashSet::new(), HashSet::new());
    while let Some(was) = found.pop() {
        if !seen.insert(was.clone()) {
            continue;
        }
        match op.predecessors_for_commit(&was) {
            Some(earlier) => found.extend_from_slice(earlier),
            None => {
                origins.insert(was);
            }
        }
    }
    origins
}

/// The operations whose records tell what `step` was made from: its own
/// first, and for a merge of operation heads, those of `ops` (the
/// operations since the workspace's last snapshot) in the merge's history.
/// jj's merge of operation heads works out the rewrites and abandons
/// between the heads from change ids and records predecessors only for the
/// rebase it makes (jj-lib `MutableRepo::merge_view`), so the rewrite that
/// rebase follows is recorded by the merged head that made it.
fn recorders<'a>(ops: &'a [Operation], step: &'a Move) -> Vec<&'a Operation> {
    let mut recorders = vec![&step.op];
    if step.merged {
        let since: HashMap<&OperationId, &Operation> = ops.iter().map(|op| (op.id(), op)).collect();
        let mut found: Vec<&OperationId> = step.op.parent_ids().iter().collect();
        let mut seen = HashSet::new();
        while let Some(id) = found.pop() {
            if let Some(op) = since.get(id).filter(|_| seen.insert(id)) {
                recorders.push(op);
                found.extend(op.parent_ids());
            }
        }
    }
    recorders
}

/// Whether following predecessors back from `now` reaches `old`, taking
/// each commit's predecessors from the first of `recorders` that recorded
/// any for it.
fn made_from(recorders: &[&Operation], now: &CommitId, old: &CommitId) -> bool {
    let predecessors = |commit: &CommitId| {
        let recorded = recorders
            .iter()
            .find_map(|op| op.predecessors_for_commit(commit));
        recorded.unwrap_or_default().to_vec()
    };
    let (mut found, mut seen) = (predecessors(now), HashSet::new());
    while let Some(commit) = found.pop() {
        if &commit == old {
            return true;
        }
        if seen.insert(commit.clone()) {
            found.extend(predecessors(&commit));
        }
    }
    false
}

/// A commit's move to another, here or down the stack below it.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Rebase {
    was: CommitId,
    now: CommitId,
}

/// A parent of a [`Rebase`]'s `was` that its `now` does not have.
struct Left {
    parent: CommitId,
    /// The parents of `now` made from `parent` ([`made_from`]).
    into: Vec<CommitId>,
}

/// Whether a move of a workspace from `was` to `now` was a decision about
/// `was` (ADR 0092), read from the operations that recorded it
/// ([`recorders`]), the move's own first. It was when they made `now` from
/// `was` ([`made_from`]), and each parent of `was` that `now` does not
/// have was left on purpose. Either the parent is still visible after the
/// move, so the move took `was` off it (a `jj rebase -s`, or `jj rebase
/// -r -d`, of the workspace's own change onto another parent), or they
/// rewrote the parent into one of `now`'s, and that rewrite counts by this
/// rule too (a describe, a `jj restore` or a git amend of the change
/// below). A rebase jj made only
/// because the commit below was hidden without such a rewrite is no
/// decision about `was`, and does not count: an abandon or a revert of the
/// change below, an import of a git branch deleted from it (#381) or moved
/// back to an earlier commit of it (#380), in the move's own operation or
/// in a head that a merge of operation heads merged. Nor does a reorder of
/// the stack, `jj rebase -r <was> -B <parent>` or `jj rebase -r <parent> -A
/// <was>`: the parent is hidden and rewritten into a child of `now`. The
/// two write the same commits and predecessor records, so the second, which takes the parent out
/// from under `was`, cannot be refused without the first (ADR 0092).
async fn rewrote(
    repo: &ReadonlyRepo,
    recorders: &[&Operation],
    was: &CommitId,
    now: &CommitId,
) -> Result<bool, SnapshotError> {
    if !made_from(recorders, now, was) {
        return Ok(false);
    }
    let store = repo.store();
    let first = Rebase {
        was: was.clone(),
        now: now.clone(),
    };
    let mut left: HashMap<Rebase, Vec<Left>> = HashMap::new();
    let mut rebases = vec![first.clone()];
    while let Some(rebase) = rebases.pop() {
        if left.contains_key(&rebase) {
            continue;
        }
        let old = store.get_commit_async(&rebase.was).await?;
        let new = store.get_commit_async(&rebase.now).await?;
        let mut lost = Vec::new();
        for parent in old.parent_ids() {
            if new.parent_ids().contains(parent) {
                continue;
            }
            let into: Vec<CommitId> = new
                .parent_ids()
                .iter()
                .filter(|new| made_from(recorders, new, parent))
                .cloned()
                .collect();
            rebases.extend(into.iter().map(|new| Rebase {
                was: parent.clone(),
                now: new.clone(),
            }));
            lost.push(Left {
                parent: parent.clone(),
                into,
            });
        }
        left.insert(rebase, lost);
    }
    let parents: Vec<CommitId> = left
        .values()
        .flatten()
        .map(|lost| lost.parent.clone())
        .collect();
    if parents.is_empty() {
        return Ok(true);
    }
    let heads = recorders[0].view().await?.heads().iter().cloned().collect();
    let visible: HashSet<CommitId> = ResolvedRevsetExpression::commits(parents)
        .intersection(&ResolvedRevsetExpression::commits(heads).ancestors())
        .evaluate(repo)
        .map_err(RevsetEvaluationError::into_backend_error)?
        .stream()
        .try_collect()
        .await
        .map_err(RevsetEvaluationError::into_backend_error)?;
    Ok(decided(&left, &visible, &first))
}

/// Whether each parent `rebase` left is in `visible`, or was rewritten into
/// a parent of its `now` by a rebase that is [`decided`] too.
fn decided(
    left: &HashMap<Rebase, Vec<Left>>,
    visible: &HashSet<CommitId>,
    rebase: &Rebase,
) -> bool {
    left[rebase].iter().all(|lost| {
        visible.contains(&lost.parent)
            || lost.into.iter().any(|new| {
                let below = Rebase {
                    was: lost.parent.clone(),
                    now: new.clone(),
                };
                decided(left, visible, &below)
            })
    })
}

impl Walk<'_> {
    /// The operations since `from`, each before every operation in its
    /// history, and the moves among them, in the same order: the operations
    /// with one parent whose view has another commit for the workspace, and
    /// the merges whose rebase made the workspace's commit ([`merged`]). An
    /// operation is since `from` when it is
    /// in the head's history and in the history of no operation there
    /// whose view has `from` for the workspace. So an operation of another
    /// client that loaded the head before `from` was written, and committed
    /// later, is one. That is a property of the graph: what the clocks
    /// said when the operations were written does not change it. `None`
    /// when the workspace was added or forgotten since, and when the
    /// operations since `from` cannot be judged: there are more than
    /// `limit` of them, the log could not be read back far enough
    /// to know them ([`Walk::read_back`]), or they could not all be put in
    /// order ([`Log::since_in_order`]).
    async fn moves(&self) -> Result<Option<Since>, SnapshotError> {
        let mut commits = Commits {
            name: self.name,
            read: HashMap::new(),
        };
        let Some(log) = self.read_back(&mut commits).await? else {
            return Ok(None);
        };
        if self.limit.is_some_and(|limit| log.since().count() > limit) {
            return Ok(None);
        }
        let Some(since) = log.since_in_order(self.repo.op_id()) else {
            return Ok(None);
        };
        let mut moves = Vec::new();
        for op in &since {
            let [parent] = op.parent_ids() else {
                moves.extend(merged(self.repo, op, &log, &mut commits).await?);
                continue;
            };
            let Some(parent) = log.ops.get(parent) else {
                return Ok(None);
            };
            match (commits.at(parent).await?, commits.at(op).await?) {
                (was, now) if was == now => {}
                (Some(was), Some(now)) => moves.push(Move {
                    op: (*op).clone(),
                    was,
                    now,
                    merged: false,
                }),
                _ => return Ok(None),
            }
        }
        let ops = since.into_iter().cloned().collect();
        Ok(Some(Since { ops, moves }))
    }

    /// Reads the operation log back from the head until the operations
    /// since `from` are known ([`Log::since`], once [`Log::settled`]): the
    /// operations before `from` are read as far as that takes, without
    /// their views. `None` when it cannot be known: the store no longer
    /// has an operation it takes.
    ///
    /// The order of the reads changes what they cost, and not what they
    /// find, so nothing bounds them: a bound would make the answer depend
    /// on the order. The operation with the latest end time is read next, as jj
    /// orders the log (`jj_lib::op_walk`): with right clocks, that reads an
    /// operation before `from` after the one that shows it is. A clock
    /// that was wrong can keep an operation since `from` waiting behind
    /// every operation before `from`, so after 1, 2, 4 and so on of those
    /// in a row, the latest of the others is read. It can also put
    /// operations before `from` ahead of the one that shows they are, and
    /// each of those is then read with its view.
    async fn read_back(&self, commits: &mut Commits<'_>) -> Result<Option<Log>, SnapshotError> {
        let mut log = Log::default();
        let head = self.repo.operation();
        log.ops.insert(head.id().clone(), head.clone());
        log.waiting.push(head.id().clone());
        let (mut patience, mut left) = (0_usize, 0_usize);
        let settled = loop {
            let at = match (log.latest(false), log.latest(true)) {
                (None, None) => break log.settled(),
                (Some(since), None) => since,
                (since, Some(before)) => {
                    let later = |since: &usize| {
                        let end = |at: usize| log.ops[&log.waiting[at]].metadata().time.end;
                        end(*since) > end(before)
                    };
                    if let Some(since) = since.filter(later) {
                        since
                    } else if left > 0 {
                        left -= 1;
                        before
                    } else {
                        patience = (2 * patience).max(1);
                        left = patience;
                        match since {
                            Some(since) => since,
                            None if log.settled() => break true,
                            None => {
                                left -= 1;
                                before
                            }
                        }
                    }
                }
            };
            let id = log.waiting.swap_remove(at);
            let op = log.ops[&id].clone();
            for parent in op.parent_ids() {
                log.load(self.repo, parent).await?;
            }
            log.read.insert(id.clone());
            if log.before.contains(&id) || commits.at(&op).await?.as_ref() == Some(self.from) {
                log.is_before(&id);
            }
        };
        Ok(settled.then_some(log))
    }

    /// Whether `step` is a move of Reef's that kept the workspace's edits
    /// in their change. An import of git refs counts only when it recorded
    /// the move as a rewrite by a decision about the commit ([`rewrote`]),
    /// as in [`came_from`] (#368, #380).
    async fn reefs_move(&self, step: &Move, trail: &mut Trail) -> Result<bool, SnapshotError> {
        let Move { op, was, now, .. } = step;
        let class = super::oplog::classify(&super::oplog::entry(op));
        let mover = class
            .workspace_id
            .map(|id| format!("{}{id}", super::workspace::REEF_WORKSPACE_PREFIX));
        let reefs = match class.kind {
            None | Some(OpKind::External) => false,
            Some(OpKind::Snapshot) if mover.as_deref() == Some(self.name.as_str()) => {
                let unfinished = self.unfinished.filter(|own| {
                    trail.base.is_none() && !trail.undone && own.commit.as_str() == now.hex()
                });
                if let Some(own) = unfinished {
                    trail.base = Some(own.disk.clone());
                }
                trail.base.is_some()
            }
            Some(OpKind::Snapshot) => match mover {
                Some(mover) => !same_change(self.repo, op, &mover, now).await?,
                None => false,
            },
            Some(OpKind::ImportRefs) => rewrote(self.repo, &[op], was, now).await?,
            Some(kind) => {
                trail.undone |= kind == OpKind::Undo;
                true
            }
        };
        Ok(reefs && kept_change(self.repo, was, now).await?)
    }
}

/// Whether Reef moved workspace `workspace`'s working-copy commit from
/// `from` to the commit `repo`'s view has for it, read from the operation
/// log (ADR 0084): every operation since that moved it is one Reef wrote,
/// an import of git refs among them only where it recorded a rewrite, and
/// none is another workspace's snapshot of the same change (ADR 0018).
/// A snapshot planned on `from` is then recorded on the view's commit
/// ([`onto_moved`]); [`Repo::begin_snapshot`] asks the same of the commit
/// its working copy was checked out from.
pub async fn moved_by_reef(
    repo: &ReadonlyRepo,
    workspace: &str,
    from: &CommitIdHex,
) -> Result<bool, SnapshotError> {
    let from = commit_id(repo, from)?;
    let followed = followed(repo, WorkspaceName::new(workspace), &from, None).await?;
    Ok(followed.is_some())
}

/// Whether the commit `repo`'s view has for workspace `workspace` holds
/// the files of `from`, the commit the workspace last snapshotted: it has
/// `from`'s tree, or the operations since moved the workspace to it by
/// decisions about `from` (ADR 0092). The next snapshot of the workspace,
/// with no edits since, then checks the view's commit out; otherwise it
/// diverges and keeps the files in a new commit. A write asks before it
/// acts on the view's commit (#569).
///
/// `known` is what an earlier call for the workspace found, and is left
/// as what this one found. When it is about `from`, only the operations
/// since it are read, not every operation since `from` (#582).
pub async fn holds_snapshot(
    repo: &ReadonlyRepo,
    workspace: &str,
    from: &CommitIdHex,
    known: &mut Option<CameFrom>,
) -> Result<bool, SnapshotError> {
    let name = WorkspaceName::new(workspace);
    let from = commit_by_hex(repo, from).await?;
    let Some(now) = repo.view().get_wc_commit_id(name) else {
        return Ok(false);
    };
    let tree = repo.store().get_commit_async(now).await?;
    if tree.tree_ids() == from.tree_ids() {
        return Ok(true);
    }
    let earlier = known.take().filter(|known| &known.from == from.id());
    *known = match earlier {
        Some(earlier) => earlier.confirm_at_head(repo, name).await?,
        None => None,
    };
    if known.is_none() && came_from(repo, name, from.id()).await? {
        *known = Some(CameFrom::at(repo, from.id().clone(), now.clone()));
    }
    Ok(known.is_some())
}

/// What [`holds_snapshot`] read from the operation log: at operation
/// `op`, which ended at `ended`, the view's commit for the workspace, `to`,
/// came from `from`.
#[derive(Clone, Debug)]
pub struct CameFrom {
    from: CommitId,
    op: OperationId,
    ended: Timestamp,
    to: CommitId,
}

impl CameFrom {
    fn at(repo: &ReadonlyRepo, from: CommitId, to: CommitId) -> Self {
        let op = repo.operation();
        Self {
            from,
            op: op.id().clone(),
            ended: op.metadata().time.end,
            to,
        }
    }

    async fn confirm_at_head(
        self,
        repo: &ReadonlyRepo,
        name: &WorkspaceName,
    ) -> Result<Option<Self>, SnapshotError> {
        let mut line = Vec::new();
        let mut op = repo.operation().clone();
        while op.id() != &self.op {
            let [parent] = op.parent_ids() else {
                return Ok(None);
            };
            // One that ended first is not after `self.op`: the log was
            // rewritten, or a clock went back.
            if op.metadata().time.end < self.ended {
                return Ok(None);
            }
            let Some(parent) = kept(repo.loader().load_operation(parent).await)? else {
                return Ok(None);
            };
            line.push(op);
            op = parent;
        }
        let mut was = self.to;
        for op in line.iter().rev() {
            let Some(now) = op.view().await?.get_wc_commit_id(name).cloned() else {
                return Ok(None);
            };
            if now == was {
                continue;
            }
            if !(reef_decided(op) || rewrote(repo, &[op], &was, &now).await?) {
                return Ok(None);
            }
            was = now;
        }
        Ok(Some(Self::at(repo, self.from, was)))
    }
}

/// Whether workspace `mover`'s working-copy commit after `op` is in the
/// change of `commit`: `op`, the mover's snapshot, rewrote the commit both
/// were on (ADR 0018). True when the mover has none: not known to be
/// another change's.
async fn same_change(
    repo: &ReadonlyRepo,
    op: &Operation,
    mover: &str,
    commit: &CommitId,
) -> Result<bool, SnapshotError> {
    let view = op.view().await?;
    let Some(movers) = view.get_wc_commit_id(WorkspaceName::new(mover)) else {
        return Ok(true);
    };
    let movers = repo.store().get_commit_async(movers).await?;
    let commit = repo.store().get_commit_async(commit).await?;
    Ok(movers.change_id() == commit.change_id())
}

/// Whether a move from `was` to `now` kept the workspace's edits in their
/// change: `now` is in `was`'s change, or is a new empty change on it (a
/// landing that rebased the change, ADR 0071), where edits made meanwhile
/// go, never into the landed commit.
async fn kept_change(
    repo: &ReadonlyRepo,
    was: &CommitId,
    now: &CommitId,
) -> Result<bool, SnapshotError> {
    let was = repo.store().get_commit_async(was).await?;
    let now = repo.store().get_commit_async(now).await?;
    if was.change_id() == now.change_id() {
        return Ok(true);
    }
    let [parent] = now.parent_ids() else {
        return Ok(false);
    };
    let parent = repo.store().get_commit_async(parent).await?;
    Ok(parent.change_id() == was.change_id() && parent.tree_ids() == now.tree_ids())
}

/// The files on disk under `root` that checking `merged` out over the
/// scanned `disk` tree would overwrite or remove, with their stamps now.
async fn overwritten(
    root: &Path,
    disk: &MergedTree,
    merged: &MergedTree,
) -> Result<Vec<(PathBuf, Option<Stamp>)>, BackendError> {
    let mut diff = disk.diff(merged, &EverythingMatcher);
    let mut stamps = Vec::new();
    while let Some(entry) = diff.next().await {
        // A path absent from the scan is not overwritten: jj's check-out
        // skips a file it does not track.
        if entry.values?.before.is_present() {
            let path = entry.path.to_fs_path_unchecked(root);
            let stamp = Stamp::of(&path);
            stamps.push((path, stamp));
        }
    }
    Ok(stamps)
}

/// The files and symlinks of the scanned `disk` tree under `root` that a
/// check-out of `merged` would overwrite or remove, with their stamps now,
/// except those at `read_back`, whose bytes [`holds`] checks instead. Other
/// paths, such as a git submodule, are not files a check-out writes to disk
/// and are left out.
async fn overwritten_not_read_back(
    root: &Path,
    disk: &MergedTree,
    merged: &MergedTree,
    read_back: &[RepoPathBuf],
) -> Result<Vec<(PathBuf, Option<Stamp>)>, BackendError> {
    use jj_lib::backend::TreeValue;
    let mut diff = disk.diff(merged, &EverythingMatcher);
    let mut stamps = Vec::new();
    while let Some(entry) = diff.next().await {
        let before = entry.values?.before;
        // A path absent from the scan is not overwritten: jj's check-out
        // skips a file it does not track.
        if !before.is_present() || read_back.contains(&entry.path) {
            continue;
        }
        if !matches!(
            before.as_resolved(),
            Some(Some(TreeValue::File { .. } | TreeValue::Symlink(_)))
        ) {
            continue;
        }
        let path = entry.path.to_fs_path_unchecked(root);
        let stamp = Stamp::of(&path);
        stamps.push((path, stamp));
    }
    Ok(stamps)
}

/// The conflicted files of the scanned `disk` tree under `root`, with their
/// stamps now: what a check-out of a tree with another arity or other
/// labels writes again with nothing else changed, and [`holds`] cannot
/// compare with a file's bytes.
async fn conflicted(
    root: &Path,
    disk: &MergedTree,
) -> Result<Vec<(PathBuf, Option<Stamp>)>, BackendError> {
    let mut conflicts = disk.conflicts();
    let mut stamps = Vec::new();
    while let Some((path, value)) = conflicts.next().await {
        value?;
        let path = path.to_fs_path_unchecked(root);
        let stamp = Stamp::of(&path);
        stamps.push((path, stamp));
    }
    Ok(stamps)
}

/// What [`reread`] found: the scanned tree as jj's scan would have read
/// it, and, for each path a check-out of the view commit wrote, the view
/// commit's value there.
struct Reread {
    tree: MergedTree,
    checked_out: BTreeMap<RepoPathBuf, MergedTreeValue>,
    /// Each of those conflicts is written with jj's shortest markers.
    shortest_markers: bool,
}

/// The scanned `disk` tree as jj's scan would have read it had the saved
/// working-copy state recorded `commit`'s conflicts, at the files a
/// check-out of `commit` wrote: each file where `commit` has a file
/// conflict whose markers parse back to that conflict unchanged. A scan
/// parses markers only where the saved state records a conflict, so after
/// a check-out of `commit` whose state was not saved they read as text
/// (issue #92). Markers that parse to anything else, an edit or another
/// commit's conflict, stay text. `None` when no file is read back.
async fn reread(disk: &MergedTree, commit: &Commit) -> Result<Option<Reread>, BackendError> {
    use jj_lib::conflicts::MIN_CONFLICT_MARKER_LEN;
    let tree = commit.tree();
    if tree.tree_ids().is_resolved() {
        return Ok(None);
    }
    let mut checked_out = BTreeMap::new();
    let mut shortest_markers = true;
    let mut diff = disk.diff(&tree, &EverythingMatcher);
    while let Some(entry) = diff.next().await {
        let values = entry.values?;
        if let Some(marker_len) = checked_out_marker_len(&tree, &entry.path, &values).await? {
            shortest_markers &= marker_len == MIN_CONFLICT_MARKER_LEN;
            checked_out.insert(entry.path, values.after);
        }
    }
    if checked_out.is_empty() {
        return Ok(None);
    }
    Ok(overlay(disk, &tree, checked_out.clone())
        .await?
        .map(|tree| Reread {
            tree,
            checked_out,
            shortest_markers,
        }))
}

/// `onto` with each path where `tree` differs from it set to `tree`'s
/// value, and each of `kept` to its own: `tree` with `onto`'s arity, so it
/// can hold `onto`'s conflicts. `None` when a conflict at one of those paths
/// has another arity.
async fn overlay(
    tree: &MergedTree,
    onto: &MergedTree,
    mut kept: BTreeMap<RepoPathBuf, MergedTreeValue>,
) -> Result<Option<MergedTree>, BackendError> {
    let mut values = Vec::new();
    let mut diff = tree.diff(onto, &EverythingMatcher);
    while let Some(entry) = diff.next().await {
        let Diff { before, after } = entry.values?;
        if let Some(value) = kept.remove(&entry.path) {
            values.push((entry.path, value));
            continue;
        }
        // Trees of different arities spell one value with different terms:
        // a path that is not conflicted has one term per side, and a
        // conflict takes `onto`'s shape where it has as many sides.
        let (before, simplified) = (before.simplify(), after.simplify());
        if before == simplified {
            continue;
        }
        let value = if !before.is_resolved() && before.num_sides() == simplified.num_sides() {
            after.update_from_simplified(before)
        } else {
            before
        };
        values.push((entry.path, value));
    }
    let mut builder = MergedTreeBuilder::new(onto.clone());
    for (path, value) in values.into_iter().chain(kept) {
        if builder.set_or_remove_merge(path, value).is_err() {
            return Ok(None);
        }
    }
    Ok(Some(builder.write_tree().await?))
}

/// The length of the markers in the file `values.before`, when it is the
/// file conflict `values.after` of `tree` as a check-out writes it: its
/// markers parse back to that conflict unchanged. `None` otherwise.
async fn checked_out_marker_len(
    tree: &MergedTree,
    path: &RepoPath,
    values: &Diff<MergedTreeValue>,
) -> Result<Option<usize>, BackendError> {
    use futures::AsyncReadExt as _;
    use jj_lib::backend::TreeValue;
    use jj_lib::conflicts::{self, MaterializedTreeValue};
    let Some(Some(TreeValue::File { id, .. })) = values.before.as_resolved() else {
        return Ok(None);
    };
    if values.after.is_resolved() {
        return Ok(None);
    }
    let store = tree.store();
    let materialized =
        conflicts::materialize_tree_value(store, path, values.after.clone(), tree.labels()).await?;
    let MaterializedTreeValue::FileConflict(file) = materialized else {
        return Ok(None);
    };
    // The marker length jj's check-out writes and its scan parses with.
    let marker_len = conflicts::choose_materialized_conflict_marker_len(&file.contents);
    let mut content = Vec::new();
    store
        .read_file(path, id)
        .await?
        .read_to_end(&mut content)
        .await
        .map_err(|error| BackendError::ReadFile {
            path: path.to_owned(),
            id: id.clone(),
            source: error.into(),
        })?;
    let parsed =
        conflicts::update_from_content(&file.unsimplified_ids, store, path, &content, marker_len)
            .await?;
    Ok((parsed == file.unsimplified_ids).then_some(marker_len))
}

/// Whether `disk` holds `value`, `path`'s value in the scanned tree: a
/// file with the same bytes, or a symlink to the same target. Anything else
/// (a conflict, a directory, a submodule) reads as changed, which only
/// costs a merge at the next snapshot.
async fn holds(
    store: &Arc<jj_lib::store::Store>,
    path: &RepoPath,
    value: &MergedTreeValue,
    disk: &Path,
) -> Result<bool, BackendError> {
    use futures::AsyncReadExt as _;
    use jj_lib::backend::TreeValue;
    let Ok(metadata) = std::fs::symlink_metadata(disk) else {
        return Ok(false);
    };
    match value.as_resolved() {
        Some(Some(TreeValue::File { id, .. })) if metadata.is_file() => {
            let Ok(on_disk) = std::fs::read(disk) else {
                return Ok(false);
            };
            let mut reader = store.read_file(path, id).await?;
            let mut stored = Vec::with_capacity(on_disk.len());
            reader
                .read_to_end(&mut stored)
                .await
                .map_err(|error| BackendError::ReadFile {
                    path: path.to_owned(),
                    id: id.clone(),
                    source: error.into(),
                })?;
            Ok(stored == on_disk)
        }
        Some(Some(TreeValue::Symlink(id))) if metadata.is_symlink() => {
            let Ok(target) = std::fs::read_link(disk) else {
                return Ok(false);
            };
            let stored = store.read_symlink(path, id).await?;
            Ok(target.to_str() == Some(stored.as_str()))
        }
        _ => Ok(false),
    }
}

/// Whether the locked working copy is stale against `repo`, by jj's
/// freshness check; [`SnapshotError::RepoBehind`] when it is newer than
/// `repo` or a sibling of it (ADR 0018). `probe` is the view's working-copy
/// commit.
async fn is_stale(
    locked: &mut LockedWorkspace<'_>,
    probe: &Commit,
    repo: &ReadonlyRepo,
    head_op: &OperationIdHex,
) -> Result<bool, SnapshotError> {
    let behind = |kind, locked: &mut LockedWorkspace<'_>| SnapshotError::RepoBehind {
        kind,
        wc_op: OperationIdHex::of(locked.locked_wc().old_operation_id()),
        repo_op: head_op.clone(),
    };
    match WorkingCopyFreshness::check_stale(locked.locked_wc(), probe, repo).await? {
        WorkingCopyFreshness::Fresh => Ok(false),
        WorkingCopyFreshness::WorkingCopyStale => Ok(true),
        WorkingCopyFreshness::Updated(_) => Err(behind(Behind::WorkingCopyNewer, locked)),
        WorkingCopyFreshness::SiblingOperation => Err(behind(Behind::SiblingOperation, locked)),
    }
}

/// Where and how a narrowed scan loads the tree state.
struct NarrowedLoad {
    root: PathBuf,
    state_path: PathBuf,
    /// The repository's, with jj's test monitor reporting the paths.
    settings: TreeStateSettings,
}

/// The changed files jj's test monitor reports for `prefixes`: each path,
/// which covers it as a file, and the `.gitignore` under it, which jj's
/// `make_fsmonitor_matcher` turns into a rescan of everything under the
/// path, which covers it as a directory. On macOS also each path's spelling
/// on disk where it differs, since jj compares paths byte for byte and a
/// case-insensitive volume reports the spelling a writer used. `None` when a
/// path cannot be narrowed to (see [`Repo::begin_snapshot`]).
fn monitor_paths(root: &Path, prefixes: &[PathBuf]) -> Option<Vec<PathBuf>> {
    #[cfg(target_os = "macos")]
    let spelling = spelling::Resolver::new(root);
    #[cfg(not(target_os = "macos"))]
    let _ = root;
    let mut paths = Vec::with_capacity(prefixes.len() * 2);
    let mut push = |path: &Path| {
        paths.push(path.to_owned());
        paths.push(path.join(".gitignore"));
    };
    for prefix in prefixes {
        let repo_path = RepoPathBuf::from_relative_path(prefix).ok()?;
        if repo_path.is_root() {
            return None;
        }
        push(prefix);
        #[cfg(target_os = "macos")]
        {
            let spelled = spelling.on_disk(prefix)?;
            if spelled != *prefix {
                push(&spelled);
            }
        }
    }
    Some(paths)
}

/// The spelling of a path on a case-insensitive volume (R1.30).
#[cfg(target_os = "macos")]
mod spelling {
    use std::ffi::{CString, OsStr};
    use std::io;
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::{Path, PathBuf};

    /// Resolves paths under one root.
    pub(super) struct Resolver<'a> {
        root: &'a Path,
        /// The root as the volume spells it; `None` if it cannot be read.
        spelled_root: Option<PathBuf>,
    }

    impl<'a> Resolver<'a> {
        pub(super) fn new(root: &'a Path) -> Self {
            Self {
                root,
                spelled_root: get_path(root).ok(),
            }
        }

        /// `relative` as the volume spells it: the longest part of it that
        /// exists, spelled from disk, then the rest as given. `None` when it
        /// cannot be read (a permission, a hard link to outside the root).
        pub(super) fn on_disk(&self, relative: &Path) -> Option<PathBuf> {
            let mut existing = relative.to_path_buf();
            let mut missing = Vec::new();
            loop {
                if existing.as_os_str().is_empty() {
                    return Some(relative.to_owned());
                }
                match std::fs::symlink_metadata(self.root.join(&existing)) {
                    Ok(_) => break,
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                        ) =>
                    {
                        missing.push(existing.file_name()?.to_owned());
                        existing.pop();
                    }
                    Err(_) => return None,
                }
            }
            let spelled = get_path(&self.root.join(&existing)).ok()?;
            let mut spelled = spelled
                .strip_prefix(self.spelled_root.as_deref()?)
                .ok()?
                .to_path_buf();
            spelled.extend(missing.iter().rev());
            Some(spelled)
        }
    }

    /// `fcntl(F_GETPATH)` on `path` itself (a symlink is not followed): the
    /// path as the volume spells it.
    fn get_path(path: &Path) -> io::Result<PathBuf> {
        let c_path = CString::new(path.as_os_str().as_bytes())?;
        let flags = libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_SYMLINK;
        #[allow(unsafe_code, reason = "FFI; the path is a NUL-terminated string")]
        // SAFETY: `c_path` is a valid C string for the whole call.
        let fd = unsafe { libc::open(c_path.as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        #[allow(unsafe_code, reason = "taking ownership of a descriptor just opened")]
        // SAFETY: `fd` is open and owned by nothing else.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut buf = vec![0_u8; usize::try_from(libc::PATH_MAX).unwrap_or(1024)];
        #[allow(
            unsafe_code,
            reason = "FFI; the buffer is PATH_MAX bytes, as F_GETPATH needs"
        )]
        // SAFETY: `F_GETPATH` writes at most `PATH_MAX` bytes, NUL included,
        // into `buf`, which is that long.
        let result = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETPATH, buf.as_mut_ptr()) };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        let len = buf.iter().position(|&byte| byte == 0).unwrap_or(buf.len());
        Ok(PathBuf::from(OsStr::from_bytes(&buf[..len])))
    }
}

/// Reef's form of the paths a snapshot left untracked.
fn untracked(
    paths: impl IntoIterator<Item = (RepoPathBuf, UntrackedReason)>,
) -> Vec<(String, UntrackedReasonKind)> {
    paths
        .into_iter()
        .map(|(path, reason)| {
            let kind = match reason {
                UntrackedReason::FileTooLarge { size, max_size } => {
                    UntrackedReasonKind::FileTooLarge { size, max_size }
                }
                UntrackedReason::FileNotAutoTracked => UntrackedReasonKind::NotAutoTracked,
            };
            (path.as_internal_file_string().to_owned(), kind)
        })
        .collect()
}
