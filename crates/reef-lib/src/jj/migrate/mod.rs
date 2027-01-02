//! Migration of a git-backed repository into Reef's own format, in a staging directory
//! (ADR 0128 decision 14, steps 1 and 2). It reads the repository and writes only under
//! [`STAGING_DIR`], which no run reuses; the swap, the locks that keep the repository still
//! across it, and the import of git's refs before it are the caller's.

mod caller;
mod convert;
mod held;
mod operations;
mod plan;
mod source;
mod staging;
mod verify;

use std::borrow::Cow;
use std::collections::HashSet;
use std::fs::Metadata;
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use jj_lib::backend::BackendError;
use jj_lib::config::ConfigGetError;
use jj_lib::op_heads_store::OpHeadsStoreError;
use jj_lib::op_store::OpStoreError;
use jj_lib::settings::UserSettings;
use jj_lib::workspace_store::{WorkspaceStore as _, WorkspaceStoreError};
use reef_objects::git::hex;
use reef_pack::{CacheError, MigrationRecord, ObjectCache};

use self::plan::Plan;
use self::source::{Layout, Source};
use super::fence::{ReefIndexStore, ReefOpHeadsStore, ReefOpStore, ReefWorkspaceStore};
use super::reef_backend::{ReefBackend, write_git_hash};
use super::repo::{CommitIdHex, OperationIdHex};
use crate::error::{Classify, ErrorKind, classify_by_source};

pub(in crate::jj) use source::parse_tree as parse_git_tree;

pub use caller::{MigrationLock, Refusal, WorkingCopies, discard, hold, lock};
pub use held::{Survey, UnheldHead, Unreadable, survey};
#[cfg(feature = "testing")]
#[doc(hidden)]
pub use staging::SYNCED;

/// The staging repository, relative to the workspace root. The swap renames it to
/// `.jj/repo`.
pub const STAGING_DIR: &str = ".jj/repo.migrating";

/// What bounds a run of [`migrate`].
#[derive(Clone, Copy, Debug)]
pub struct MigrateOptions<'a> {
    /// The free space to leave on the volume. A run that finds less stops.
    pub min_free_bytes: u64,
    /// Set it to stop the run at its next check.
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
    /// Every git object's size uncompressed, added up.
    pub git_raw: u64,
    /// How many objects git has.
    pub git_count: u64,
    /// The bytes jj's operation store has allocated: two small files for each operation, and
    /// each takes a whole block.
    pub op_store: u64,
    /// The bytes jj's table of git extras has allocated, which a run copies while it
    /// converts.
    pub git_extras: u64,
    /// The free space on the repository's volume.
    pub free: u64,
}

/// What staging may take for each git object beyond its bytes: its index and record rows, its
/// pack record, a commit's two copies of its message and the rounding of small files.
const PER_OBJECT: u64 = 1000;

impl SizeEstimate {
    /// The free space a run typically needs to leave `floor` free: four times git's objects,
    /// as much again as the operation store, and the floor. It is not enough for a history of
    /// large directories, which git stores as small deltas, or of very many small objects.
    pub fn typical_free(&self, floor: u64) -> u64 {
        self.git_objects
            .saturating_mul(4)
            .saturating_add(self.op_store)
            .saturating_add(floor)
    }

    /// The free space to warn below: every git object uncompressed and half as much again,
    /// 1,000 bytes for each, the operation store and half as much again, git's extras and the
    /// floor. The halves are for tree entries and views, which hold longer ids than git's. It
    /// is under the typical figure where git's objects barely compress.
    pub fn upper_free(&self, floor: u64) -> u64 {
        self.git_raw
            .saturating_add(self.git_raw / 2)
            .saturating_add(self.git_count.saturating_mul(PER_OBJECT))
            .saturating_add(self.op_store)
            .saturating_add(self.op_store / 2)
            .saturating_add(self.git_extras)
            .saturating_add(floor)
    }
}

/// What a migration converted, and what the repository it staged does not carry over whole.
#[derive(Debug)]
pub struct Migrated {
    /// The source's operation heads that were converted. A swap compares them with the heads
    /// it finds under jj's op heads lock.
    pub op_heads: Vec<OperationIdHex>,
    /// The commits with a conflict, which are among the unresolved.
    pub conflicted_commits: usize,
    /// The commits converted with more than one parent or tree term, parents first: a
    /// store limits how many of each a commit has.
    pub merges_and_conflicts: Vec<CommitShape>,
    /// Of the commits converted, the git ids that will not resolve in the migrated
    /// repository. A commit that only a git ref names and a predecessor git no longer has
    /// were not converted, and are not listed.
    pub unresolved_commits: Vec<CommitIdHex>,
    /// Of the trees converted, and the root trees of conflicted commits, the git ids that
    /// will not resolve.
    pub unresolved_trees: Vec<String>,
    /// Files that are Git LFS pointers: the content they stand for is not in the store.
    pub lfs_pointers: u64,
    /// The git refs of annotated tags, whose message, tagger and signature are not converted.
    /// They stay in the git repository.
    pub annotated_tags: Vec<String>,
    /// The git refs of notes, which are not converted and stay in the git repository.
    pub note_refs: Vec<String>,
    /// Reef's own jj workspaces (`reef-` and a workspace id), which the staged repository's
    /// workspace map leaves out.
    pub reef_workspaces: Vec<String>,
    /// Entries of `.jj/repo` that the staging repository does not carry.
    pub not_carried: Vec<String>,
    /// The git ids of the commits converted.
    commits: HashSet<gix::ObjectId>,
}

/// How wide a converted commit is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitShape {
    /// Its git id.
    pub id: CommitIdHex,
    /// Its parents.
    pub parents: usize,
    /// Its tree terms: 1, or for a conflict each side and base.
    pub trees: usize,
}

/// Why a repository was not migrated. The source is as it was in every case.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum MigrateError {
    /// Not the main workspace of a git-backed repository with jj's own stores, or one with
    /// something in the way of the staging directory or the swap.
    #[error("{} cannot be migrated: {reason}", path.display())]
    Unsupported {
        /// The workspace root.
        path: PathBuf,
        /// What it has instead.
        reason: String,
    },
    /// The git repository is shallow.
    #[error("the git repository is shallow: run `{git} fetch --unshallow`, then migrate again")]
    Shallow {
        /// `git` naming the repository.
        git: String,
    },
    /// An object the history reaches has a replace ref.
    #[error(
        "git object {id} is replaced by a ref under refs/replace: delete it with \
         `{git} replace -d {id}`, then migrate again"
    )]
    Replaced {
        /// The replaced object.
        id: String,
        /// `git` naming the repository.
        git: String,
    },
    /// The git repository lacks an object the history reaches.
    #[error("{object}{needed_by} is not in the git repository: {remedy}; then migrate again")]
    Missing {
        /// The object's kind and id.
        object: String,
        /// What names it: empty, or a phrase with a leading space.
        needed_by: String,
        /// What to run.
        remedy: String,
    },
    /// A git object's bytes do not hash to its id.
    #[error(
        "git object {id} does not read back as itself (`{git} fsck` reports it): restore it, \
         then migrate again"
    )]
    Corrupt {
        /// The object.
        id: String,
        /// `git` naming the repository.
        git: String,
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
        "workspace `{name}` {reason}: restore its directory, or run `{forget}`; then migrate \
         again"
    )]
    Workspace {
        /// The workspace's name.
        name: String,
        /// What is wrong with it.
        reason: String,
        /// The command that forgets it and touches nothing in the directory.
        forget: String,
    },
    /// Another run holds the repository's [`MigrationLock`].
    #[error(
        "another migration check holds {}: try again when it finishes",
        path.display()
    )]
    InProgress {
        /// The `.jj` directory.
        path: PathBuf,
    },
    /// A `jj` command holds a user's workspace.
    #[error(
        "workspace `{name}` at {} is locked by a `jj` command: wait for it to finish, then \
         check again",
        path.display()
    )]
    Busy {
        /// The workspace's name.
        name: String,
        /// Its directory.
        path: PathBuf,
    },
    /// The staging repository does not say what the source says.
    #[error("the converted repository differs from its source: {0}")]
    Differs(String),
    /// The volume has less than the free space to keep.
    #[error("{free} bytes are free, under the {floor} to keep: make room, then migrate again")]
    LowDiskSpace {
        /// The free space found.
        free: u64,
        /// The free space to keep.
        floor: u64,
    },
    /// The caller set [`MigrateOptions::cancel`].
    #[error("migration cancelled")]
    Cancelled,
    /// A staging directory, an earlier run's or this failed run's own, is still there.
    #[error("{}", leftover(path, why, *only_copy))]
    Leftover {
        /// The staging directory.
        path: PathBuf,
        /// Why it is still there.
        why: String,
        /// `.jj/repo` is missing, so the directory must not be removed.
        only_copy: bool,
        /// The failure of the run that was removing it, if a run had one.
        #[source]
        run: Option<Box<MigrateError>>,
    },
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
            Self::Shallow { .. }
            | Self::Replaced { .. }
            | Self::Missing { .. }
            | Self::Unrepresentable { .. }
            | Self::Workspace { .. }
            | Self::Cancelled => ErrorKind::Conflict,
            Self::LowDiskSpace { .. } | Self::InProgress { .. } | Self::Busy { .. } => {
                ErrorKind::Unavailable
            }
            Self::Corrupt { .. } | Self::Differs(_) => ErrorKind::Internal,
            Self::Leftover { run, .. } => {
                run.as_ref().map_or(ErrorKind::Conflict, |run| run.kind())
            }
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

fn leftover(path: &Path, why: &str, only_copy: bool) -> String {
    let path = path.display();
    if only_copy {
        format!("{path} is kept ({why}): keep it, put `.jj/repo` back, then migrate again")
    } else {
        format!("{path} could not be removed ({why}): remove it, then migrate again")
    }
}

/// `word` as a shell reads it back, quoted only when it must be.
pub fn quoted(word: &str) -> Cow<'_, str> {
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"/._-".contains(&byte);
    if !word.is_empty() && word.bytes().all(plain) {
        return Cow::Borrowed(word);
    }
    Cow::Owned(format!("'{}'", word.replace('\'', r"'\''")))
}

/// `git` on the repository at `git_dir`, to start a command a message prints.
fn git_command(git_dir: &Path) -> String {
    format!("git --git-dir={}", quoted(&git_dir.to_string_lossy()))
}

/// `jj` naming the repository whose main workspace is at `workspace_root`, quoted, to start
/// a command to print.
pub fn jj_command(workspace_root: &Path) -> String {
    let root = std::path::absolute(workspace_root).unwrap_or_else(|_| workspace_root.to_owned());
    format!("jj -R {}", quoted(&root.to_string_lossy()))
}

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
        let free = free_bytes(&self.volume).map_err(io_at(&self.volume))?;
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

    /// Counts one object or operation of `bytes` bytes. A cancel is seen at once; free space
    /// is read every 1,000 of them or 64 MiB, and so at least once for each batch written.
    fn tick(&mut self, bytes: usize) -> Result<()> {
        self.step.done += 1;
        self.bytes += bytes;
        let report = self.step.done.is_multiple_of(1000);
        if report || self.step.done == self.step.total {
            (self.progress)(self.step);
        }
        self.check_cancel()?;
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

/// With the `testing` feature, aborts the process at the point `REEF_MIGRATE_ABORT` names.
fn hit(point: Point) {
    #[cfg(feature = "testing")]
    if std::env::var("REEF_MIGRATE_ABORT").is_ok_and(|wanted| wanted == format!("{point:?}")) {
        std::process::abort();
    }
    let _ = point;
}

/// The bytes a process that is not privileged may still write to `path`'s volume.
pub(in crate::jj) fn free_bytes(path: &Path) -> io::Result<u64> {
    let stat = nix::sys::statvfs::statvfs(path)?;
    #[allow(
        clippy::useless_conversion,
        reason = "the field types differ by target"
    )]
    Ok(u64::from(stat.blocks_available()).saturating_mul(u64::from(stat.fragment_size())))
}

/// The bytes the file has allocated.
fn allocated(metadata: &Metadata) -> u64 {
    metadata.blocks().saturating_mul(512)
}

/// `measure` of every file under `dir`, added up, or 0 when there is no such directory.
fn files_size(dir: &Path, measure: fn(&Metadata) -> u64) -> Result<u64> {
    let mut size = 0;
    let mut dirs = vec![dir.to_owned()];
    while let Some(dir) = dirs.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(io_at(&dir)(error)),
        };
        for entry in entries {
            let entry = entry.map_err(io_at(&dir))?;
            let metadata = entry.metadata().map_err(io_at(&dir))?;
            if metadata.is_dir() {
                dirs.push(entry.path());
            } else {
                size += measure(&metadata);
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
        git_objects += files_size(&dir, Metadata::len)?;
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
    let (mut git_raw, mut git_count) = (0, 0);
    for id in layout.git.objects.iter().map_err(MigrateError::git)? {
        let id = match id {
            Ok(id) => id,
            // An alternate whose directory is gone holds no objects, as git has it.
            Err(error)
                if error.depth() == 0
                    && error
                        .io_error()
                        .is_some_and(|io| io.kind() == io::ErrorKind::NotFound) =>
            {
                continue;
            }
            Err(error) => return Err(MigrateError::git(error)),
        };
        // A size to plan by: an object that cannot be read is left out, and the run names
        // it if the history needs it.
        if let Ok(header) = layout.git.find_header(id) {
            git_raw += header.size();
            git_count += 1;
        }
    }
    Ok(SizeEstimate {
        git_objects,
        git_raw,
        git_count,
        op_store: files_size(&layout.repo_path.join("op_store"), allocated)?,
        git_extras: files_size(&layout.repo_path.join("store/extra"), allocated)?,
        free: free_bytes(&layout.repo_path).map_err(io_at(&layout.repo_path))?,
    })
}

/// Converts the git-backed repository whose main workspace is at `workspace_root` into a
/// Reef repository at [`STAGING_DIR`], and returns once that reads back as its source and is
/// synced. It writes nowhere else: not to the repository, nor to git, nor to a working copy.
///
/// A [`STAGING_DIR`] that is already there is removed first, once the source's layout has
/// been read and accepted, and a run that fails or is cancelled removes its own: no run
/// reuses one. Two runs on one repository must not overlap, since each removes what the
/// other writes: the caller holds a lock that keeps them apart. The caller also keeps the
/// repository still while this runs if the result is to be swapped in, and has imported git's
/// refs and HEAD: the new view has what jj's view had.
///
/// # Errors
///
/// [`MigrateError`], which names what stands in the way and the way out. The source is
/// unchanged, and no staging directory is left unless the error names it.
pub async fn migrate(
    workspace_root: &Path,
    settings: &UserSettings,
    options: MigrateOptions<'_>,
    progress: &mut dyn FnMut(Progress),
) -> Result<Migrated> {
    let layout = Layout::read(workspace_root)?;
    staging::remove(workspace_root)?;
    let staging = workspace_root.join(STAGING_DIR);
    // `create_dir`, so that one that has reappeared is an error.
    std::fs::create_dir(&staging).map_err(io_at(&staging))?;
    let watch = Watch {
        options,
        progress,
        volume: layout.repo_path.clone(),
        step: Progress {
            step: Step::Objects,
            done: 0,
            total: 0,
        },
        bytes: 0,
    };
    match run(layout, workspace_root, &staging, settings, watch).await {
        Ok(migrated) => Ok(migrated),
        Err(error) => Err(match staging::remove(workspace_root) {
            Ok(()) => error,
            Err(kept) => {
                let (why, only_copy) = match kept {
                    MigrateError::Leftover { why, only_copy, .. } => (why, only_copy),
                    other => (other.to_string(), false),
                };
                MigrateError::Leftover {
                    path: staging,
                    why,
                    only_copy,
                    run: Some(Box::new(error)),
                }
            }
        }),
    }
}

/// What of `.jj/repo` is copied as it is. `jj config --repo` finds the repository's settings
/// by the id, or in the file or link jj used before that.
const SETTINGS: [&str; 2] = ["config-id", "config.toml"];

/// Fills the new directory `staging`, reads it back and syncs it.
async fn run(
    layout: Layout,
    workspace_root: &Path,
    staging: &Path,
    settings: &UserSettings,
    mut watch: Watch<'_>,
) -> Result<Migrated> {
    watch.check()?;
    for name in [
        "source",
        "store",
        "op_store",
        "op_heads",
        "index",
        "workspace_store",
        "submodule_store",
    ] {
        let dir = staging.join(name);
        std::fs::create_dir(&dir).map_err(io_at(&dir))?;
    }
    let scratch = staging.join("source");
    let source = Source::open(layout, workspace_root, &scratch, settings).await?;
    hit(Point::ScratchReady);
    let plan = Plan::new(&source, workspace_root, &watch).await?;

    for (file, name) in [
        ("store/type", ReefBackend::NAME),
        ("op_store/type", ReefOpStore::NAME),
        ("op_heads/type", ReefOpHeadsStore::NAME),
        ("index/type", ReefIndexStore::NAME),
        ("workspace_store/type", ReefWorkspaceStore::NAME),
    ] {
        let path = staging.join(file);
        std::fs::write(&path, name).map_err(io_at(&path))?;
    }
    let not_carried = copy_repo_files(&source.layout.repo_path, staging)?;
    ReefIndexStore::init(&staging.join("index")).map_err(MigrateError::load)?;
    let workspaces =
        ReefWorkspaceStore::init(&staging.join("workspace_store")).map_err(MigrateError::load)?;
    for (name, path) in &plan.workspaces {
        workspaces.add(name, path)?;
    }

    let store = staging.join("store/reef");
    let cache = ObjectCache::init_unshared(&store)?;
    // The store records the git hash of the repository it is made from (R4.16).
    let git_hash = convert::git_hash(source.layout.git.object_hash());
    write_git_hash(&store, git_hash).map_err(io_at(&store))?;
    let record = MigrationRecord::open(&store)?;
    let objects = convert::convert(&source, &plan, &cache, record, &mut watch).await?;
    // The read-back reads what is on disk, through a cache of its own.
    drop(cache);

    let commit = |id: &_| objects.commit(id);
    let rewritten = operations::rewrite(&source, &plan, &commit, staging, &mut watch).await?;

    hit(Point::ReadingBack);
    let unresolved = verify::read_back(
        &source,
        &plan,
        &objects.map,
        &rewritten,
        staging,
        settings,
        &mut watch,
    )
    .await?;
    let (annotated_tags, note_refs) = source::kept_in_git(&source.layout.git)?;

    let migrated = Migrated {
        commits: plan.commits.iter().map(|(id, _)| *id).collect(),
        op_heads: source.op_heads.iter().map(OperationIdHex::of).collect(),
        conflicted_commits: objects.conflicted.len(),
        merges_and_conflicts: objects.merges_and_conflicts,
        unresolved_commits: unresolved
            .commits
            .iter()
            .map(|id| CommitIdHex::of(&jj_lib::backend::CommitId::from_bytes(id.as_bytes())))
            .collect(),
        unresolved_trees: unresolved
            .trees
            .iter()
            .map(|id| hex(id.as_bytes()))
            .collect(),
        lfs_pointers: objects.lfs_pointers,
        annotated_tags,
        note_refs,
        reef_workspaces: plan.reef_workspaces.into_iter().collect(),
        not_carried,
    };
    std::fs::remove_dir_all(&scratch).map_err(io_at(&scratch))?;
    // A read finds objects by id and leaves the other indexes unread, which compaction uses.
    reef_pack::check_databases(&store)?;
    staging::sync_tree(staging)?;
    staging::sync(&workspace_root.join(".jj"))?;
    Ok(migrated)
}

/// Copies what `.jj/repo` holds outside its stores, and the submodule store, and returns
/// the names of the entries it does not know.
fn copy_repo_files(repo_path: &Path, staging: &Path) -> Result<Vec<String>> {
    let submodules = repo_path.join("submodule_store");
    for entry in std::fs::read_dir(&submodules).map_err(io_at(&submodules))? {
        let entry = entry.map_err(io_at(&submodules))?;
        let to = staging.join("submodule_store").join(entry.file_name());
        source::copy_contents(&entry.path(), &to)?;
    }
    let mut not_carried = Vec::new();
    for entry in std::fs::read_dir(repo_path).map_err(io_at(repo_path))? {
        let entry = entry.map_err(io_at(repo_path))?;
        let (from, to) = (entry.path(), staging.join(entry.file_name()));
        match entry.file_name().to_str() {
            // A lock of jj's, there while something syncs with git.
            Some(
                "store"
                | "op_store"
                | "op_heads"
                | "index"
                | "workspace_store"
                | "submodule_store"
                | "git_import_export.lock",
            ) => {}
            Some(name) if SETTINGS.contains(&name) => {
                let link = entry.file_type().map_err(io_at(&from))?.is_symlink();
                if link {
                    let target = std::fs::read_link(&from).map_err(io_at(&from))?;
                    std::os::unix::fs::symlink(target, &to).map_err(io_at(&to))?;
                } else {
                    source::copy_contents(&from, &to)?;
                }
            }
            _ => not_carried.push(entry.file_name().to_string_lossy().into_owned()),
        }
    }
    not_carried.sort();
    Ok(not_carried)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cancel_is_seen_at_the_next_object() {
        let cancel = AtomicBool::new(false);
        let mut progress = |_| {};
        let mut watch = Watch {
            options: MigrateOptions {
                min_free_bytes: 0,
                cancel: &cancel,
            },
            progress: &mut progress,
            volume: PathBuf::from("."),
            step: Progress {
                step: Step::Objects,
                done: 0,
                total: 100_000,
            },
            bytes: 0,
        };
        assert!(watch.tick(1).is_ok());
        cancel.store(true, Ordering::Relaxed);
        assert!(matches!(watch.tick(1), Err(MigrateError::Cancelled)));
    }
}
