//! Migration of a git-backed repository into Reef's own format, in a staging directory
//! (ADR 0128 decision 14, steps 1 and 2). It reads the repository and writes only under
//! [`STAGING_DIR`]; the swap, the locks that keep the repository still across it, and the
//! import of git's refs before it are the caller's.

#![allow(
    dead_code,
    unused_imports,
    reason = "the next commits of this series use it"
)]

mod convert;
mod operations;
mod plan;
mod source;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use jj_lib::backend::BackendError;
use jj_lib::config::ConfigGetError;
use jj_lib::op_heads_store::OpHeadsStoreError;
use jj_lib::op_store::OpStoreError;
use jj_lib::settings::UserSettings;
use jj_lib::workspace_store::WorkspaceStoreError;
use reef_pack::CacheError;

use self::plan::Plan;
use self::source::{Layout, Source};
use super::repo::CommitIdHex;
use crate::error::{Classify, ErrorKind, classify_by_source};

/// The staging repository, relative to the workspace root. The swap renames it to
/// `.jj/repo`.
pub const STAGING_DIR: &str = ".jj/repo.migrating";

/// What bounds a run of [`migrate`].
#[derive(Clone, Copy, Debug)]
pub struct MigrateOptions<'a> {
    /// The free space to leave on the volume. A run that finds less stops and keeps the
    /// staging directory.
    pub min_free_bytes: u64,
    /// Set it to stop the run at its next check, keeping the staging directory.
    pub cancel: &'a AtomicBool,
}

/// The part of [`migrate`] that is running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Converting files, symlinks, trees and commits.
    Objects,
    /// Rewriting operations and views.
    Operations,
    /// Comparing the staging repository with the source.
    ReadBack,
}

/// How far a step has got, reported every 1,000 objects or operations and at its end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Progress {
    /// The running step.
    pub step: Step,
    /// What the step has done. [`Step::ReadBack`] may pass `total`, by the pairs it meets
    /// twice.
    pub done: usize,
    /// What the step has to do.
    pub total: usize,
}

/// What a migration may take, told before it starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SizeEstimate {
    /// The bytes git's object files take, alternates included.
    pub git_objects: u64,
    /// Every git object's size uncompressed, added up: the worst the store could take.
    pub git_raw: u64,
    /// The bytes jj's operation store takes.
    pub op_store: u64,
    /// The free space on the repository's volume.
    pub free: u64,
}

impl SizeEstimate {
    /// The free space to ask for before a first run that leaves `floor` free: four times
    /// git's objects, as much again as the operation store, and the floor.
    pub fn required_free(&self, floor: u64) -> u64 {
        self.git_objects
            .saturating_mul(4)
            .saturating_add(self.op_store)
            .saturating_add(floor)
    }
}

/// What a staging repository that read back as its source does not carry over whole.
#[derive(Debug)]
pub struct Migrated {
    /// The commits with a conflict, which are among the unresolved.
    pub conflicted_commits: usize,
    /// Git commit ids that will not resolve in the migrated repository.
    pub unresolved_commits: Vec<CommitIdHex>,
    /// Git tree ids that will not resolve.
    pub unresolved_trees: Vec<String>,
    /// Files that are Git LFS pointers: the content they stand for is not in the store.
    pub lfs_pointers: u64,
    /// Entries of `.jj/repo` that the staging repository does not carry.
    pub not_carried: Vec<String>,
}

/// Why a repository was not migrated. The source is as it was in every case.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum MigrateError {
    /// Not the main workspace of a git-backed repository with jj's own stores, or one with
    /// something in the way of the swap.
    #[error("{} cannot be migrated: {reason}", path.display())]
    Unsupported {
        /// The workspace root.
        path: PathBuf,
        /// What it has instead.
        reason: String,
    },
    /// The git repository is shallow.
    #[error("the git repository is shallow: run `git fetch --unshallow`, then migrate again")]
    Shallow,
    /// An object the history reaches has a replace ref.
    #[error(
        "git object {id} is replaced by a ref under refs/replace: delete it with \
         `git replace -d {id}`, then migrate again"
    )]
    Replaced {
        /// The replaced object.
        id: String,
    },
    /// The git repository lacks an object the history reaches.
    #[error(
        "{object}{needed_by} is not in the git repository: fetch it (in a partial clone, \
         remove the remote's partialclonefilter and run `git fetch --refetch`), or drop the \
         operations that name it with `jj op abandon`; then migrate again"
    )]
    Missing {
        /// The object's kind and id.
        object: String,
        /// What names it: empty, or a phrase with a leading space.
        needed_by: String,
    },
    /// A git object's bytes do not hash to its id.
    #[error(
        "git object {id} does not read back as itself (`git fsck` reports it): restore it, \
         then migrate again"
    )]
    Corrupt {
        /// The object.
        id: String,
    },
    /// Something Reef's format cannot hold.
    #[error(
        "Reef cannot hold {object}: {reason}. Rewrite the history that reaches it, or keep \
         the repository on git"
    )]
    Unrepresentable {
        /// The commit, tree or path.
        object: String,
        /// Why.
        reason: String,
    },
    /// A workspace's working copy cannot be found or read.
    #[error(
        "workspace `{name}` {reason}: restore its directory, or run \
         `jj workspace forget {name}`; then migrate again"
    )]
    Workspace {
        /// The workspace's name.
        name: String,
        /// What is wrong with it.
        reason: String,
    },
    /// An earlier run paired a git object with another Reef object.
    #[error(
        "git object {git} was paired with the Reef object {kept} by an earlier run: delete \
         `{STAGING_DIR}`, then migrate again"
    )]
    StalePairing {
        /// The git object.
        git: String,
        /// The Reef object that keeps the pairing.
        kept: String,
    },
    /// The staging repository does not say what the source says.
    #[error("the converted repository differs from its source: {0}")]
    Differs(String),
    /// The volume has less than the free space to keep.
    #[error(
        "{free} bytes are free, under the {floor} to keep: make room, then migrate again. \
         `{STAGING_DIR}` is kept"
    )]
    LowDiskSpace {
        /// The free space found.
        free: u64,
        /// The free space to keep.
        floor: u64,
    },
    /// The caller set [`MigrateOptions::cancel`].
    #[error("migration cancelled; `{STAGING_DIR}` is kept for the next run")]
    Cancelled,
    /// A file could not be read or written.
    #[error("{}", path.display())]
    Io {
        /// The path.
        path: PathBuf,
        /// The failure.
        source: io::Error,
    },
    /// The staging store failed.
    #[error("the staging store")]
    Cache(#[from] CacheError),
    /// jj's backend failed.
    #[error(transparent)]
    Backend(#[from] BackendError),
    /// The operation store failed.
    #[error("the operation store")]
    OpStore(#[from] OpStoreError),
    /// The operation heads store failed.
    #[error("the operation heads")]
    OpHeads(#[from] OpHeadsStoreError),
    /// The workspace store failed.
    #[error("the workspace store")]
    WorkspaceStore(#[from] WorkspaceStoreError),
    /// jj's settings for the git backend are invalid.
    #[error(transparent)]
    Settings(#[from] ConfigGetError),
    /// Reading the git repository failed.
    #[error("read the git repository")]
    Git(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// A repository or one of its stores did not open.
    #[error("open a repository")]
    Load(#[source] Box<dyn std::error::Error + Send + Sync>),
}

impl MigrateError {
    fn git(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::Git(Box::new(error))
    }

    fn load(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::Load(Box::new(error))
    }

    fn unrepresentable(object: impl Into<String>, reason: impl Into<String>) -> Self {
        Self::Unrepresentable {
            object: object.into(),
            reason: reason.into(),
        }
    }
}

impl Classify for MigrateError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::Unsupported { .. } => ErrorKind::Unsupported,
            Self::Shallow
            | Self::Replaced { .. }
            | Self::Missing { .. }
            | Self::Unrepresentable { .. }
            | Self::Workspace { .. }
            | Self::StalePairing { .. }
            | Self::Cancelled => ErrorKind::Conflict,
            Self::LowDiskSpace { .. } => ErrorKind::Unavailable,
            Self::Corrupt { .. } | Self::Differs(_) => ErrorKind::Internal,
            Self::Io { source, .. } => classify_by_source(source),
            Self::Cache(error) => error.kind(),
            Self::Backend(error) => classify_by_source(error),
            Self::OpStore(error) => classify_by_source(error),
            Self::OpHeads(error) => classify_by_source(error),
            Self::WorkspaceStore(error) => classify_by_source(error),
            Self::Settings(_) => ErrorKind::InvalidArgument,
            Self::Git(error) | Self::Load(error) => classify_by_source(error.as_ref()),
        }
    }
}

type Result<T, E = MigrateError> = std::result::Result<T, E>;

fn io_at(path: &Path) -> impl FnOnce(io::Error) -> MigrateError + use<'_> {
    move |source| MigrateError::Io {
        path: path.to_owned(),
        source,
    }
}

/// The caller's bounds, checked as the work goes.
struct Watch<'a> {
    options: MigrateOptions<'a>,
    progress: &'a mut dyn FnMut(Progress),
    volume: PathBuf,
    step: Progress,
    /// Bytes converted since free space was last read.
    bytes: usize,
}

impl Watch<'_> {
    fn check_cancel(&self) -> Result<()> {
        if self.options.cancel.load(Ordering::Relaxed) {
            return Err(MigrateError::Cancelled);
        }
        Ok(())
    }

    fn check(&mut self) -> Result<()> {
        self.check_cancel()?;
        self.bytes = 0;
        let free = free_bytes(&self.volume)?;
        let floor = self.options.min_free_bytes;
        if free < floor {
            return Err(MigrateError::LowDiskSpace { free, floor });
        }
        Ok(())
    }

    fn start(&mut self, step: Step, total: usize) -> Result<()> {
        self.step = Progress {
            step,
            done: 0,
            total,
        };
        self.check()
    }

    /// Counts one object or operation of `bytes` bytes.
    fn tick(&mut self, bytes: usize) -> Result<()> {
        self.step.done += 1;
        self.bytes += bytes;
        let report = self.step.done.is_multiple_of(1000);
        if report || self.step.done == self.step.total {
            (self.progress)(self.step);
        }
        if report || self.bytes >= 64 << 20 {
            self.check()?;
        }
        Ok(())
    }
}

/// A place a test can kill a migration.
#[derive(Clone, Copy, Debug)]
enum Point {
    ScratchReady,
    ObjectsFlushed,
    BatchRecorded,
    OperationWritten,
    ReadingBack,
}

/// With the `testing` feature, aborts the process at the point `REEF_MIGRATE_ABORT` names:
/// `ObjectsFlushed`, or `ObjectsFlushed:3` for the third time there.
fn hit(point: Point) {
    #[cfg(feature = "testing")]
    if let Ok(wanted) = std::env::var("REEF_MIGRATE_ABORT") {
        static HITS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let (name, count) = wanted.split_once(':').unwrap_or((&wanted, "1"));
        if name == format!("{point:?}")
            && count.parse() == Ok(HITS.fetch_add(1, Ordering::SeqCst) + 1)
        {
            std::process::abort();
        }
    }
    let _ = point;
}

fn free_bytes(path: &Path) -> Result<u64> {
    let stat = nix::sys::statvfs::statvfs(path).map_err(|errno| io_at(path)(errno.into()))?;
    #[allow(
        clippy::useless_conversion,
        reason = "the field types differ by target"
    )]
    Ok(u64::from(stat.blocks_available()).saturating_mul(u64::from(stat.fragment_size())))
}

/// The bytes of every file under `dir`, or 0 when there is none.
fn files_size(dir: &Path) -> Result<u64> {
    let mut size = 0;
    let mut dirs = vec![dir.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).map_err(io_at(&dir))? {
            let entry = entry.map_err(io_at(&dir))?;
            let metadata = entry.metadata().map_err(io_at(&dir))?;
            if metadata.is_dir() {
                dirs.push(entry.path());
            } else {
                size += metadata.len();
            }
        }
    }
    Ok(size)
}

/// The size a migration of the repository whose main workspace is at `workspace_root` may
/// take. It reads every git object's header and writes nothing.
///
/// # Errors
///
/// The repository is not one [`migrate`] can read, or reading it fails.
pub fn estimate(workspace_root: &Path) -> Result<SizeEstimate> {
    let layout = Layout::read(workspace_root)?;
    let mut git_objects = 0;
    let mut dirs = vec![layout.git.objects.store_ref().path().to_owned()];
    let mut seen = Vec::new();
    while let Some(dir) = dirs.pop() {
        if seen.contains(&dir) {
            continue;
        }
        git_objects += files_size(&dir)?;
        let alternates = dir.join("info/alternates");
        match std::fs::read_to_string(&alternates) {
            Ok(lines) => dirs.extend(
                lines
                    .lines()
                    .filter(|line| !line.is_empty() && !line.starts_with('#'))
                    .map(|line| dir.join(line)),
            ),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_at(&alternates)(error)),
        }
        seen.push(dir);
    }
    let mut git_raw = 0;
    for id in layout.git.objects.iter().map_err(MigrateError::git)? {
        let id = id.map_err(MigrateError::git)?;
        let header = layout.git.find_header(id).map_err(MigrateError::git)?;
        git_raw += header.size();
    }
    Ok(SizeEstimate {
        git_objects,
        git_raw,
        op_store: files_size(&layout.repo_path.join("op_store"))?,
        free: free_bytes(&layout.repo_path)?,
    })
}
