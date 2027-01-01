//! Offline restore from a backup (R1.18, ADR 0020): `reef restore` runs it
//! in-process with no daemon, holding the state directory's single-instance
//! lock so none can start meanwhile.
//!
//! It logs at `debug` only: it runs in the CLI, which reports what it did.
//!
//! 1. Refuse a manifest without `complete` (an interrupted backup), and a
//!    database copy from a newer schema than this binary knows.
//! 2. Check everything before writing anything: an existing database is
//!    replaced only with `--force`, and so is a repository whose live op
//!    heads cannot be read, or are not all in the backup's `heads.json` (the
//!    live repository is newer than the backup; restoring it goes back in
//!    time). A repository the manifest lists as `missing` is not touched;
//!    the report names it, and the git data a restored one uses that the
//!    backup does not hold (`left_out`). A live `.git` the copy cannot write
//!    all of into is refused, and so is a link out of the backup where the
//!    repository's data belongs (`holds_data`). Any other link is not copied
//!    over a live file or directory, and one that leads out of the backup is
//!    restored as a link; the report names both. git's symbolic refs stored
//!    as links are restored as they are (#761). Refused too: a backup inside a
//!    directory the restore moves aside, and a live `.git` that leads into the
//!    live `.jj/repo`.
//! 3. Each repository's `.jj/repo` copy staged beside its target (the
//!    manifest's, or `<root>/.jj/repo` with `--root`), and its stored
//!    artifacts (R3.02) beside `<state>/repos/<id>/artifacts`, so a failed
//!    copy changes nothing. Before the first change, the store marks cleared
//!    of every Reef-backend repository the backup's database names (the staged
//!    copies' were cleared as they were made), so a restore that stops half way
//!    leaves none. Then the database copy into place, the old database renamed
//!    aside with its WAL and shared-memory files, so SQLite cannot replay them
//!    over the copy. A backup from before R3.02 has no artifacts, and its
//!    evidence reads them as absent.
//! 4. Each staged copy renamed into place, the live one renamed aside first.
//!    A failure from here, or once the old database is aside, says the restore
//!    is not finished and names what was set aside; the staged copies not yet
//!    in place are removed. What was replaced is kept under `.replaced-<nanos>`
//!    names and listed in the report: the way back from a `--force`. A
//!    colocated repository's `.git` is created from the copy if missing;
//!    otherwise the backup's objects are added (none removed) and its refs
//!    written over.
//!    With `--root` on a directory without a working copy, jj's `default`
//!    working copy is recreated there and its files checked out.
//! 5. In the restored database: the repository's new paths with `--root`;
//!    with `--into` another state directory than the backup's, every path
//!    under the old one (workspaces, base cache entries, stores) moved to
//!    the same place under the new one, and workspaces under `~/.reef`
//!    (#260) moved to `repos/<repo-id>/ws/` under it unless it is the
//!    default state directory;
//!    R1.15's restart grace on every active lease, `meta.last_backup_at`
//!    set to the backup's time (so GC's retention floor follows it),
//!    `restored_from`, `restored_at`, and `rematerialize_pending`, which
//!    makes the next daemon start rematerialize every active workspace
//!    (rebuilding a directory that is gone instead of reclaiming it); and
//!    the restored identity authority retired (R3.03), since its private
//!    key is not in the backup: the next start makes a new one, and every
//!    certificate the old one issued still verifies.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reef_error::ErrorChain;
use reef_lib::error::{Classify, ErrorKind, classify_by_source};
use reef_lib::jj::{
    BackendKind, OperationIdHex, RecreateWorkingCopyError, Repo, UserSettings, op_heads_dir,
};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::backup::{
    Existing, HEADS_FILE, Held, MANIFEST_VERSION, MANIFEST_VERSION_PARTIAL, Manifest,
    ManifestError, MissingRepo, RepoManifest, SQLITE_FILE, copy_tree, is_within, lexical,
    read_op_heads, repo_dir, walk_copy,
};
use crate::backend::fs_util::restore_mtime;
use crate::config::{Config, ConfigError, DB_FILE, LOCK_FILE, LeaseSection};
use crate::daemon::PrivateDirError;
use crate::db::{
    Db, DbError, META_LAST_BACKUP_AT, META_REMATERIALIZE_PENDING, META_RESTORED_AT,
    META_RESTORED_FROM, SCHEMA_VERSION,
};
use crate::error::{Advice, Advise};
use crate::lease::{LeaseError, LeaseManager};
use crate::lock::{InstanceLock, LockError};
use crate::model::{RepoId, Timestamp, WorkspaceState};

/// What to restore, and where.
#[derive(Clone, Debug)]
pub struct RestoreOptions {
    /// The state directory to restore into.
    pub into: PathBuf,
    /// Only this repository's jj state (the database is restored whole).
    pub repo: Option<RepoId>,
    /// Restore the repository at this root instead of its registered one;
    /// needs [`RestoreOptions::repo`] when the backup has several.
    pub root: Option<PathBuf>,
    /// Replace an existing database, and repositories newer than the
    /// backup.
    pub force: bool,
    /// `[lease]`: the restart grace given every active lease.
    pub lease: LeaseSection,
    /// The jj settings a recreated working copy is written with.
    pub settings: UserSettings,
}

impl RestoreOptions {
    /// Options from the effective configuration: its state directory, lease
    /// settings, and jj settings; nothing else set.
    pub fn from_config(config: &Config) -> Result<RestoreOptions, RestoreError> {
        Ok(RestoreOptions {
            into: config.paths.state_dir.clone(),
            repo: None,
            root: None,
            force: false,
            lease: config.file.lease.clone(),
            settings: config
                .jj_settings()
                .map_err(|error| RestoreError::Settings(error.to_string()))?,
        })
    }
}

/// The state directory's files a restore writes. A restore runs offline,
/// so unlike [`crate::config::Paths`] this has no socket: a state directory
/// too deep for one (with the socket moved by `REEF_SOCKET` or the config
/// file) is restorable.
struct StateFiles {
    state_dir: PathBuf,
    db: PathBuf,
    lock: PathBuf,
}

impl StateFiles {
    fn in_dir(state_dir: &Path) -> StateFiles {
        StateFiles {
            state_dir: state_dir.to_owned(),
            db: state_dir.join(DB_FILE),
            lock: state_dir.join(LOCK_FILE),
        }
    }
}

/// What a restore did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestoreReport {
    /// The repositories restored, and where their `.jj/repo` went.
    pub repos: Vec<(RepoId, PathBuf)>,
    /// The repositories the backup has no copy of; empty when `--repo` named
    /// one it has.
    pub missing: Vec<MissingRepo>,
    /// Git data the restored repositories use that the backup does not hold
    /// ([`RepoManifest::left_out`]): each one's id and path.
    pub left_out: Vec<(RepoId, PathBuf)>,
    /// The restored repositories that use another entry's git directory
    /// ([`RepoManifest::git_in`]): each one's id and that entry's.
    pub git_in: Vec<(RepoId, String)>,
    /// Files of the backup that do not hold what their names say, and were not restored:
    /// the repository's own were kept.
    pub damaged: Vec<PathBuf>,
    /// Active workspace records in the restored database.
    pub workspaces_kept: u64,
    /// Leases given the restart grace.
    pub leases_extended: u64,
    /// The `default` working copy was recreated at `--root`.
    pub default_workspace_recreated: bool,
    /// What the restore replaced, kept beside it under a `.replaced-<nanos>`
    /// name: the old database and each repository's old `.jj/repo`. Nothing
    /// removes them; they are the way back from a `--force`.
    pub replaced: Vec<PathBuf>,
    /// Where the backup has a link: the live files and directories kept in
    /// its place, and the links restored although the backup does not hold
    /// what they lead to. And each repository not restored whose store marks
    /// could not be cleared.
    pub warnings: Vec<String>,
}

/// Failure of a restore.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RestoreError {
    /// The manifest could not be read.
    #[error(transparent)]
    Manifest(#[from] ManifestError),
    /// The manifest has no `complete`: the backup was interrupted.
    #[error("{} is an interrupted backup: its manifest is not marked complete", .0.display())]
    Incomplete(PathBuf),
    /// The manifest is a newer format than this binary reads.
    #[error(
        "{} is backup format {found}; this reef reads formats {MANIFEST_VERSION} and {MANIFEST_VERSION_PARTIAL}",
        path.display()
    )]
    UnsupportedVersion {
        /// The manifest.
        path: PathBuf,
        /// Its version.
        found: u32,
    },
    /// The manifest holds a value this binary cannot read.
    #[error("{}: {what}", path.display())]
    BadManifest {
        /// The manifest.
        path: PathBuf,
        /// What is wrong.
        what: String,
    },
    /// The database copy is a newer schema than this binary knows.
    #[error("the backup's database is schema version {found}; this reef supports {SCHEMA_VERSION}")]
    SchemaTooNew {
        /// Its `user_version`.
        found: u32,
    },
    /// `--repo` names a repository the backup does not have.
    #[error("the backup has no repository {0}")]
    NoSuchRepo(RepoId),
    /// `--repo` names a repository the backup could not copy.
    #[error("the backup has no copy of repository {}: {}", .0.id, .0.error)]
    NotBackedUp(MissingRepo),
    /// `--root` with several repositories and no `--repo`.
    #[error("--root needs --repo: the backup names {0} repositories")]
    RootNeedsRepo(usize),
    /// The backup holds a link out of itself where it should hold data.
    #[error("{}", not_held(link, to))]
    BackupLink {
        /// The link, in the backup.
        link: PathBuf,
        /// What it says it leads to.
        to: PathBuf,
    },
    /// A repository's live `.git` or `.jj/repo` cannot be written into.
    #[error("cannot restore into {}", path.display())]
    LivePath {
        /// The `.git` or `.jj/repo`.
        path: PathBuf,
        /// What is in the way.
        #[source]
        source: io::Error,
    },
    /// The backup is inside a directory the restore moves aside.
    #[error("the backup at {} is inside {}, which the restore moves aside", backup.display(), moved.display())]
    BackupInTheWay {
        /// The backup.
        backup: PathBuf,
        /// The directory it is in.
        moved: PathBuf,
    },
    /// `--root` for a repository whose git directory is not in its copy and would not be
    /// found from there.
    #[error("repository {repo} keeps its git directory at {}, which its copy in the backup does not hold, and from {} it would not be found: {}", git.display(), root.display(), instead(holder.as_deref(), git))]
    RootWithoutGit {
        /// The repository.
        repo: RepoId,
        /// Its git directory.
        git: PathBuf,
        /// The `--root` asked for.
        root: PathBuf,
        /// The entry of the backup that holds the git directory.
        holder: Option<String>,
    },
    /// A step failed after the restore had begun to replace things.
    #[error("the restore is not finished; {}", left_as(replaced, not_restored))]
    Unfinished {
        /// What it had renamed aside, as [`RestoreReport::replaced`] lists it.
        replaced: Vec<PathBuf>,
        /// The roots of the repositories it had not finished.
        not_restored: Vec<PathBuf>,
        /// The step that failed.
        #[source]
        source: Box<RestoreError>,
    },
    /// A database exists and `--force` was not given.
    #[error("{} exists; restoring replaces it", .0.display())]
    DbExists(PathBuf),
    /// A live repository has operations the backup does not.
    #[error("repository {repo} at {} has operations newer than the backup", path.display())]
    NewerLive {
        /// The repository.
        repo: RepoId,
        /// Its `.jj/repo`.
        path: PathBuf,
    },
    /// A live repository's operation heads cannot be read, so whether it is
    /// newer than the backup is unknown.
    #[error("cannot read the operation heads of repository {repo}: {}", path.display())]
    LiveUnreadable {
        /// The repository.
        repo: RepoId,
        /// The file or directory that is missing or damaged.
        path: PathBuf,
        /// Whether the repository shares its working copy with git.
        colocated: bool,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
    /// The target state directory is another user's (RX.01, S-01).
    #[error("{} is owned by uid {uid}, not by uid {euid}, which runs the restore", path.display())]
    NotOwned {
        /// The state directory.
        path: PathBuf,
        /// Its owner.
        uid: u32,
        /// The restore's effective uid.
        euid: u32,
    },
    /// A daemon holds the state directory.
    #[error(transparent)]
    Lock(#[from] LockError),
    /// The state directory's paths did not resolve.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// The jj settings could not be built.
    #[error("build the jj settings: {0}")]
    Settings(String),
    /// A file could not be read or written.
    #[error("restore {}", path.display())]
    Io {
        /// The path.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
    /// The restored database failed.
    #[error(transparent)]
    Db(#[from] DbError),
    /// The restart grace could not be applied.
    #[error("apply the lease restart grace")]
    Leases(#[from] LeaseError),
    /// The `default` working copy could not be recreated.
    #[error("recreate the default working copy at {}", root.display())]
    WorkingCopy {
        /// The root.
        root: PathBuf,
        /// The underlying error.
        #[source]
        source: RecreateWorkingCopyError,
    },
}

impl Classify for RestoreError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::Manifest(error) => error.kind(),
            Self::Incomplete(_)
            | Self::BackupLink { .. }
            | Self::BackupInTheWay { .. }
            | Self::RootWithoutGit { .. }
            | Self::UnsupportedVersion { .. }
            | Self::RootNeedsRepo(_)
            | Self::BadManifest { .. }
            | Self::Settings(_) => ErrorKind::InvalidArgument,
            Self::NoSuchRepo(_) | Self::NotBackedUp(_) => ErrorKind::NotFound,
            Self::NotOwned { .. } => ErrorKind::PermissionDenied,
            Self::DbExists(_) => ErrorKind::AlreadyExists,
            Self::SchemaTooNew { .. }
            | Self::NewerLive { .. }
            | Self::LiveUnreadable { .. }
            | Self::LivePath { .. } => ErrorKind::Conflict,
            Self::Lock(error) => error.kind(),
            Self::Config(error) => error.kind(),
            Self::Io { source, .. } => classify_by_source(source),
            Self::Db(error) => error.kind(),
            Self::Leases(error) => error.kind(),
            Self::WorkingCopy { source, .. } => source.kind(),
            Self::Unfinished { source, .. } => source.kind(),
        }
    }
}

impl Advise for RestoreError {
    fn advice(&self) -> Option<Advice> {
        match self {
            Self::Lock(_) => Some(Advice::run(
                "Restore is offline: stop the daemon first.",
                ["reef", "daemon", "stop"],
            )),
            Self::NotOwned { .. } => Some(Advice::hint(
                "Restore as the user who owns that state directory, or into a new one with --into.",
            )),
            Self::DbExists(_) => Some(Advice::hint(
                "Pass --force to replace the daemon's current state with the backup's.",
            )),
            Self::NewerLive { .. } => Some(Advice::hint(
                "The repository has work the backup lacks; --force discards it and goes back to the backup.",
            )),
            Self::LiveUnreadable {
                colocated: false, ..
            } => Some(Advice::hint(
                "--force replaces the repository with the backup's copy and keeps the damaged one under a .replaced- name.",
            )),
            Self::LiveUnreadable {
                colocated: true, ..
            } => Some(Advice::hint(
                "--force replaces .jj/repo with the backup's copy and keeps the damaged one under a .replaced- name. The branches in .git go back to the backup's too, and no copy of the old ones is kept: copy .git first to keep them.",
            )),
            Self::NotBackedUp(_) => Some(Advice::hint(
                "An older backup that has it can restore it, along with that backup's database.",
            )),
            Self::Incomplete(_) => Some(Advice::hint(
                "The backup did not finish; take a new one with `reef backup`.",
            )),
            Self::BackupLink { .. } => Some(Advice::hint(
                "Nothing was changed. --repo restores the backup's other repositories, one at a time. For this one, replace the link in the backup with a copy of what it should hold, or replace the one in the repository and take a new backup. reef 0.5.1 and earlier wrote such links and could delete files behind them: recover those from a clone, a remote, or a system backup.",
            )),
            Self::LivePath { .. } => Some(Advice::hint(
                "Nothing was changed. Move the path the error names out of the way, or restore that repository into a new directory with --root and --repo. --repo also restores the backup's other repositories.",
            )),
            Self::BackupInTheWay { .. } => Some(Advice::hint(
                "Nothing was changed. Move the backup out of that directory and restore it from there.",
            )),
            Self::RootWithoutGit { .. } => Some(Advice::hint("Nothing was changed.")),
            Self::Unfinished { .. } => Some(Advice::hint(
                "Some of the restore is in place and some is not. Fix what failed, then run the same restore again with --force. What was set aside stays where it is; no copy of a .git is set aside.",
            )),
            Self::SchemaTooNew { .. } | Self::UnsupportedVersion { .. } => Some(Advice::hint(
                "A newer reef took this backup; restore it with that version.",
            )),
            _ => None,
        }
    }
}

fn io_at(path: &Path) -> impl FnOnce(io::Error) -> RestoreError + use<> {
    let path = path.to_owned();
    move |source| RestoreError::Io { path, source }
}

/// One repository to restore, checked.
struct Target<'a> {
    entry: &'a RepoManifest,
    id: RepoId,
    /// Where `.jj/repo` goes.
    jj: PathBuf,
    /// The root it belongs to.
    root: PathBuf,
    /// Where its artifacts go: `<into>/repos/<id>/artifacts` (R3.02).
    artifacts: PathBuf,
    /// The links in its backup directory, by their paths in it, not copied
    /// because something live is in their place.
    kept: Vec<PathBuf>,
}

/// A repository's staged copies.
struct Staged {
    /// `.jj/repo`'s; none where another entry's replaces the same directory.
    jj: Option<PathBuf>,
    /// The artifacts', when the backup has them.
    artifacts: Option<PathBuf>,
}

/// Restores the backup at `src`; see the module docs. Blocks; no daemon may
/// run on `opts.into`.
pub fn restore(src: &Path, opts: &RestoreOptions) -> Result<RestoreReport, RestoreError> {
    // 1.
    let manifest = Manifest::read(src)?;
    let manifest_path = src.join(super::backup::MANIFEST_FILE);
    if manifest.version > MANIFEST_VERSION_PARTIAL {
        return Err(RestoreError::UnsupportedVersion {
            path: manifest_path,
            found: manifest.version,
        });
    }
    if !manifest.complete {
        return Err(RestoreError::Incomplete(manifest_path));
    }
    let schema = backup_schema(&src.join(SQLITE_FILE))?;
    if schema > SCHEMA_VERSION {
        return Err(RestoreError::SchemaTooNew { found: schema });
    }
    let paths = StateFiles::in_dir(&opts.into);
    // Held for the whole restore: what is read by name must have been there to read.
    let source = Held::open(src).map_err(io_at(src))?;
    match crate::daemon::ensure_private_dir(&paths.state_dir, true) {
        Ok(Some(mode)) => crate::daemon::log_tightened(&paths.state_dir, mode),
        Ok(None) => {}
        Err(PrivateDirError::NotOwned { path, uid, euid }) => {
            return Err(RestoreError::NotOwned { path, uid, euid });
        }
        Err(PrivateDirError::Io { path, source }) => return Err(RestoreError::Io { path, source }),
    }
    let _lock = InstanceLock::acquire(&paths.lock)?;

    // 2.
    let mut targets = targets(src, &manifest, opts)?;
    let mut warnings = Vec::new();
    for target in &mut targets {
        warnings.extend(check_links(src, target)?);
    }
    if paths.db.exists() && !opts.force {
        return Err(RestoreError::DbExists(paths.db.clone()));
    }

    // 3. Every copy staged first, so a failure leaves nothing changed.
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_nanos();
    let mut staging = Staging::default();
    let staged = stage_all(src, &targets, stamp, &mut staging)?;
    still_there(&source)?;
    // Before the first change, so that a restore that stops from here on leaves no mark.
    warnings.extend(clear_marks(&src.join(SQLITE_FILE), &targets)?);
    // From here a failure names what was set aside.
    let mut replaced = Vec::new();
    let mut restored = 0;
    let unfinished = |replaced: &[PathBuf], restored: usize, error| RestoreError::Unfinished {
        replaced: replaced.to_vec(),
        not_restored: targets[restored..]
            .iter()
            .map(|target| target.root.clone())
            .collect(),
        source: Box::new(error),
    };
    if let Err(error) = restore_db(
        &src.join(SQLITE_FILE),
        &paths.db,
        stamp,
        &mut replaced,
        &mut staging,
    ) {
        return Err(if replaced.is_empty() {
            error
        } else {
            unfinished(&replaced, 0, error)
        });
    }

    // 4. and 5.
    let applied = apply(
        src,
        &manifest,
        &targets,
        &staged,
        &paths,
        opts,
        stamp,
        &mut replaced,
        &mut restored,
    )
    .and_then(|applied| still_there(&source).map(|()| applied))
    .map_err(|error| unfinished(&replaced, restored, error))?;
    Ok(report(
        &manifest, &targets, opts, &applied, replaced, warnings,
    ))
}

/// What a finished restore of `targets` reports.
fn report(
    manifest: &Manifest,
    targets: &[Target<'_>],
    opts: &RestoreOptions,
    applied: &Applied,
    replaced: Vec<PathBuf>,
    warnings: Vec<String>,
) -> RestoreReport {
    RestoreReport {
        repos: targets
            .iter()
            .map(|target| (target.id, target.jj.clone()))
            .collect(),
        missing: match opts.repo {
            Some(_) => Vec::new(),
            None => manifest.missing.clone(),
        },
        left_out: targets
            .iter()
            .flat_map(|target| {
                let paths = target.entry.left_out.iter();
                paths.map(|path| (target.id, path.clone()))
            })
            .collect(),
        git_in: targets
            .iter()
            .filter_map(|target| Some((target.id, target.entry.git_in.clone()?)))
            .collect(),
        damaged: applied.damaged.clone(),
        replaced,
        workspaces_kept: u64::try_from(applied.workspaces_kept).unwrap_or(u64::MAX),
        leases_extended: u64::try_from(applied.leases_extended).unwrap_or(u64::MAX),
        default_workspace_recreated: applied.default_workspace_recreated,
        warnings,
    }
}

/// Fails unless the backup is still where the restore began to read it.
fn still_there(source: &Held) -> Result<(), RestoreError> {
    if source.is_in_place() {
        return Ok(());
    }
    Err(RestoreError::Io {
        path: source.path().to_owned(),
        source: io::Error::new(
            io::ErrorKind::NotFound,
            "the backup was moved, replaced or removed while it was read",
        ),
    })
}

/// What a restore has written beside its targets. Whatever is not renamed into place by
/// the time this is dropped is removed, a copy that failed part-way included.
#[derive(Default)]
struct Staging(Vec<PathBuf>);

impl Drop for Staging {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = crate::backend::fs_util::remove_all(path);
        }
    }
}

/// Step 3 for every repository.
fn stage_all(
    src: &Path,
    targets: &[Target<'_>],
    stamp: u128,
    staging: &mut Staging,
) -> Result<Vec<Staged>, RestoreError> {
    let mut staged: Vec<Staged> = Vec::with_capacity(targets.len());
    for (index, target) in targets.iter().enumerate() {
        // Workspaces of one repository share its `.jj/repo` (#774): one entry's replaces
        // it, the one whose `.git` was copied with it, or else the last copied.
        let shares = |other: &Target<'_>| other.jj == target.jj;
        let from = targets
            .iter()
            .position(|other| shares(other) && other.entry.colocated)
            .or_else(|| targets.iter().rposition(shares));
        staged.push(stage_repo(
            src,
            target,
            stamp,
            from == Some(index),
            staging,
        )?);
    }
    Ok(staged)
}

/// What steps 4 and 5 did.
struct Applied {
    workspaces_kept: usize,
    leases_extended: usize,
    default_workspace_recreated: bool,
    damaged: Vec<PathBuf>,
}

/// Steps 4 and 5. What is renamed aside goes on `replaced` as it happens, and
/// `restored` counts the repositories done.
#[allow(clippy::too_many_arguments, reason = "the parts of one restore")]
fn apply(
    src: &Path,
    manifest: &Manifest,
    targets: &[Target<'_>],
    staged: &[Staged],
    paths: &StateFiles,
    opts: &RestoreOptions,
    stamp: u128,
    replaced: &mut Vec<PathBuf>,
    restored: &mut usize,
) -> Result<Applied, RestoreError> {
    let mut default_workspace_recreated = false;
    let mut damaged = Vec::new();
    for (target, staged) in targets.iter().zip(staged) {
        damaged.extend(swap_repo(src, target, staged, stamp, replaced)?);
        if opts.root.is_some() && !target.root.join(".jj/working_copy").exists() {
            pollster::block_on(Repo::recreate_default_working_copy(
                &target.root,
                &opts.settings,
            ))
            .map_err(|source| RestoreError::WorkingCopy {
                root: target.root.clone(),
                source,
            })?;
            default_workspace_recreated = true;
        }
        *restored += 1;
    }

    // 5.
    let (workspaces_kept, leases_extended) = finish_db(src, manifest, targets, paths, opts)?;
    tracing::debug!(
        src = %src.display(),
        into = %paths.state_dir.display(),
        repo_count = targets.len(),
        workspaces_kept,
        leases_extended,
        default_workspace_recreated,
        "restored from backup"
    );
    Ok(Applied {
        workspaces_kept,
        leases_extended,
        default_workspace_recreated,
        damaged,
    })
}

/// The last part of [`RestoreError::Unfinished`].
fn left_as(replaced: &[PathBuf], not_restored: &[PathBuf]) -> String {
    let names = |paths: &[PathBuf]| {
        let names: Vec<String> = paths
            .iter()
            .map(|path| path.display().to_string())
            .collect();
        names.join(", ")
    };
    let mut said = if replaced.is_empty() {
        "nothing had been set aside".to_owned()
    } else {
        format!("set aside: {}", names(replaced))
    };
    if !not_restored.is_empty() {
        said = format!("{said}; not restored: {}", names(not_restored));
    }
    said
}

/// `~/.reef` in its spellings (as given and canonical), unless `to` is the
/// platform's default state directory, whose workspaces live there (#260).
fn default_workspace_base_elsewhere(to: &Path) -> Vec<PathBuf> {
    let Ok(defaults) = reef_client::paths::platform_defaults() else {
        return Vec::new();
    };
    let canonical_or = |path: &Path| fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let Some(home) = defaults.home else {
        return Vec::new();
    };
    if canonical_or(&defaults.state_dir) == to {
        return Vec::new();
    }
    let base = home.join(crate::config::WORKSPACE_BASE_DIR);
    let mut spellings = vec![base.clone(), canonical_or(&base)];
    spellings.dedup();
    spellings
}

/// Step 5: the restored database's new paths, lease grace, and `meta`.
/// Returns the active workspaces kept and the leases extended.
fn finish_db(
    src: &Path,
    manifest: &Manifest,
    targets: &[Target<'_>],
    paths: &StateFiles,
    opts: &RestoreOptions,
) -> Result<(usize, usize), RestoreError> {
    let db = Arc::new(Db::open(&paths.db)?);
    if opts.root.is_some() {
        for target in targets {
            let canonical = |path: &Path| fs::canonicalize(path).map_err(io_at(path));
            db.set_repository_paths(
                target.id,
                &canonical(&target.root)?,
                &canonical(&target.jj)?,
            )?;
        }
    }
    // Rows hold the state directory both as configured and canonical (a
    // workspace's path is canonicalized at create): move both spellings.
    let canonical_or = |path: &Path| fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let to = canonical_or(&paths.state_dir);
    if canonical_or(&manifest.state_dir) != to {
        let mut spellings = vec![
            manifest.state_dir.clone(),
            canonical_or(&manifest.state_dir),
        ];
        spellings.dedup();
        for from in spellings {
            let relocated = db.relocate_state_dir(&from, &to)?;
            tracing::debug!(
                from = %from.display(),
                to = %to.display(),
                relocated,
                "paths moved to the new state directory"
            );
        }
        // Workspaces under `~/.reef` (#260) are outside the state directory.
        // Restored into a state directory that does not use `~/.reef`,
        // they move into its own root and are rebuilt there; left where
        // they were, the restored daemon would adopt, and later remove, a
        // running daemon's workspace directories.
        for base in default_workspace_base_elsewhere(&to) {
            let relocated = db.relocate_workspace_base(&base, &to)?;
            tracing::debug!(
                from = %base.display(),
                to = %to.display(),
                relocated,
                "workspaces moved into the new state directory"
            );
        }
    }
    // Offline: nothing subscribes, so the heartbeats go nowhere.
    let presence = Arc::new(crate::presence::PresenceHub::new(
        crate::presence::Limits::default(),
    ));
    let leases = LeaseManager::new(opts.lease.clone(), Arc::clone(&db), Weak::new(), presence);
    let leases_extended = leases.apply_restart_grace()?;
    let workspaces_kept = db
        .workspaces(None, &[WorkspaceState::Active, WorkspaceState::Releasing])?
        .len();
    if let Some(created) = parse_rfc3339(&manifest.created_at) {
        db.set_meta(META_LAST_BACKUP_AT, &created.0.to_string())?;
    }
    db.set_meta(META_RESTORED_FROM, &src.display().to_string())?;
    db.set_meta(META_RESTORED_AT, &Timestamp::now().0.to_string())?;
    // The authority's private key is never in a backup (R3.03): the
    // restored authority is retired, so the next start makes a new one,
    // whatever key file the state directory holds.
    let retired = db.retire_authorities(Timestamp::now())?;
    tracing::debug!(authority_count = retired, "retired the restored authority");
    db.set_meta(META_REMATERIALIZE_PENDING, "1")?;
    // The original may still push: the copy must not take its pushes for its own.
    db.clear_push_records()?;
    Ok((workspaces_kept, leases_extended))
}

/// Clears the store marks of each Reef-backend repository the database at `db` names: it knows
/// less of every store than the daemon did when the marks were made. Names each one it could
/// not do, of those the restore does not replace.
fn clear_marks(db: &Path, targets: &[Target<'_>]) -> Result<Vec<String>, RestoreError> {
    let mut warnings = Vec::new();
    for (id, jj_repo_path) in repositories_in(db)? {
        let failure = match crate::repo::read_store_type(&jj_repo_path) {
            Some(BackendKind::Reef) => Repo::clear_reef_on_store(&jj_repo_path.join("store/reef"))
                .err()
                .map(|error| ErrorChain(&error).to_string()),
            Some(_) => None,
            None => Some("its store/type cannot be read".to_owned()),
        };
        // A damaged or absent repository is what a restore is run to replace.
        if let Some(failure) = failure
            && !targets.iter().any(|target| target.id == id)
        {
            warnings.push(format!(
                "the store marks of repository {id} at {} were not cleared: {failure}",
                jj_repo_path.display()
            ));
        }
    }
    Ok(warnings)
}

/// Each repository the database at `db` names, and its `.jj/repo`. Read without opening it as
/// a [`Db`], which would migrate the backup's copy.
fn repositories_in(db: &Path) -> Result<Vec<(RepoId, PathBuf)>, RestoreError> {
    let failed = |error: rusqlite::Error| RestoreError::Io {
        path: db.to_owned(),
        source: io::Error::other(error),
    };
    let conn = open_read_only(db).map_err(failed)?;
    let mut statement = conn
        .prepare("SELECT id, jj_repo_path FROM repositories ORDER BY registered_at, id")
        .map_err(failed)?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get(0)?, PathBuf::from(row.get::<_, String>(1)?)))
        })
        .map_err(failed)?;
    rows.collect::<Result<_, _>>().map_err(failed)
}

/// The repositories to restore, checked against step 2's refusal rule.
fn targets<'a>(
    src: &Path,
    manifest: &'a Manifest,
    opts: &RestoreOptions,
) -> Result<Vec<Target<'a>>, RestoreError> {
    let chosen: Vec<&RepoManifest> = match opts.repo {
        Some(id) => {
            let hex = id.as_hex();
            vec![manifest.repo(&hex).ok_or_else(|| {
                match manifest.missing.iter().find(|repo| repo.id == hex) {
                    Some(repo) => RestoreError::NotBackedUp(repo.clone()),
                    None => RestoreError::NoSuchRepo(id),
                }
            })?]
        }
        None => manifest.repos.iter().collect(),
    };
    // A partial backup of several repositories may list one: `--root` must
    // still say which it means.
    let registered = chosen.len() + manifest.missing.len();
    if opts.root.is_some() && opts.repo.is_none() && registered > 1 {
        return Err(RestoreError::RootNeedsRepo(registered));
    }
    let backup = fs::canonicalize(src).map_err(io_at(src))?;
    let mut targets = Vec::with_capacity(chosen.len());
    for entry in chosen {
        let id: RepoId = entry.id.parse().map_err(|_| RestoreError::BadManifest {
            path: src.join(super::backup::MANIFEST_FILE),
            what: format!("{:?} is not a repository id", entry.id),
        })?;
        let (root, jj) = match &opts.root {
            Some(root) => (root.clone(), root.join(".jj/repo")),
            None => (entry.root.clone(), entry.jj_repo_path.clone()),
        };
        let artifacts = opts
            .into
            .join("repos")
            .join(id.to_string())
            .join(crate::artifacts::ARTIFACTS_DIR);
        if opts.root.is_some() && !entry.colocated {
            reachable_git(src, entry, id, &root, &jj)?;
        }
        for moved in [&jj, &artifacts] {
            if is_within(&backup, moved).map_err(io_at(moved))? {
                return Err(RestoreError::BackupInTheWay {
                    backup: src.to_owned(),
                    moved: moved.clone(),
                });
            }
        }
        if fs::symlink_metadata(&jj).is_ok() && !opts.force {
            if !jj.exists() {
                let source = io::Error::new(
                    io::ErrorKind::NotFound,
                    "it is a link to nothing, which --force sets aside",
                );
                return Err(RestoreError::LivePath { path: jj, source });
            }
            let backed_up = backup_heads(&repo_dir(src, id))?;
            let live = live_heads(id, &jj, entry.colocated)?;
            if live.iter().any(|head| !backed_up.contains(head)) {
                return Err(RestoreError::NewerLive { repo: id, path: jj });
            }
        }
        targets.push(Target {
            entry,
            id,
            jj,
            root,
            artifacts,
            kept: Vec::new(),
        });
    }
    Ok(targets)
}

/// Refuses `--root` for a repository whose `git_target` leads out of its `.jj/repo` and,
/// from `jj` below `root`, not to where it led: a second workspace's always, another's when
/// nothing is there.
fn reachable_git(
    src: &Path,
    entry: &RepoManifest,
    repo: RepoId,
    root: &Path,
    jj: &Path,
) -> Result<(), RestoreError> {
    let named = repo_dir(src, repo).join("repo/store/git_target");
    let Ok(target) = fs::read(named) else {
        return Ok(());
    };
    let target = PathBuf::from(OsStr::from_bytes(&target));
    let from = lexical(&entry.jj_repo_path.join("store").join(&target));
    let to = lexical(&jj.join("store").join(&target));
    let real = |path: &Path| fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let second = entry.jj_repo_path != entry.root.join(".jj/repo");
    if to.starts_with(jj) || real(&from) == real(&to) || (!second && to.is_dir()) {
        return Ok(());
    }
    Err(RestoreError::RootWithoutGit {
        repo,
        git: from,
        root: root.to_owned(),
        holder: entry.git_in.clone(),
    })
}

/// What [`RestoreError::RootWithoutGit`] says works.
fn instead(holder: Option<&str>, git: &Path) -> String {
    match holder {
        Some(holder) => format!(
            "restore the whole backup without --root, or move the repository with --repo {holder} --root <dir>"
        ),
        None => format!(
            "restore it without --root, with {} where it was",
            git.display()
        ),
    }
}

/// The op heads of the live `.jj/repo` at `jj`.
fn live_heads(
    repo: RepoId,
    jj: &Path,
    colocated: bool,
) -> Result<Vec<OperationIdHex>, RestoreError> {
    let unreadable = |path: PathBuf| {
        move |source| RestoreError::LiveUnreadable {
            repo,
            path,
            colocated,
            source,
        }
    };
    let dir = op_heads_dir(jj).map_err(unreadable(jj.join("op_heads/type")))?;
    read_op_heads(jj).map_err(unreadable(jj.join(dir)))
}

/// Step 2's links (#761): refuses a link out of the backup where the
/// repository's data belongs, a live `.git` that leads into the live
/// `.jj/repo`, and one the copy cannot write all of into. Fills `target.kept`,
/// and returns a warning for each live path it keeps and for each other link
/// that leads out of the backup or to nothing.
fn check_links(src: &Path, target: &mut Target<'_>) -> Result<Vec<String>, RestoreError> {
    let held = repo_dir(src, target.id);
    let real = fs::canonicalize(&held).map_err(io_at(&held))?;
    // The swap moves `.jj/repo` aside, and such a `.git` with it.
    let dot_git = target.root.join(".git");
    if let Ok(led_to) = fs::canonicalize(&dot_git)
        && is_within(&led_to, &target.jj).map_err(io_at(&target.jj))?
    {
        return Err(RestoreError::LivePath {
            path: dot_git,
            source: io::Error::other("it leads into .jj/repo, which the restore moves aside"),
        });
    }
    let mut warnings = Vec::new();
    for entry in walkdir::WalkDir::new(&held)
        .min_depth(1)
        .sort_by_file_name()
    {
        let entry = entry.map_err(|error| RestoreError::Io {
            path: held.clone(),
            source: error.into(),
        })?;
        if !entry.path_is_symlink() {
            continue;
        }
        let link = entry.into_path();
        let to = fs::read_link(&link).map_err(io_at(&link))?;
        let relative = link.strip_prefix(&held).unwrap_or(&link);
        let git = in_git(relative);
        if git.is_some_and(|(_, path)| is_symbolic_ref(path, &to)) {
            continue;
        }
        let leads_out = !fs::canonicalize(&link).is_ok_and(|to| to.starts_with(&real));
        let Some((git_dir, path)) = git.filter(|(_, path)| !holds_data(path)) else {
            if leads_out {
                return Err(RestoreError::BackupLink { link, to });
            }
            continue;
        };
        let live = if git_dir == "git" {
            target.root.join(".git").join(path)
        } else {
            target.jj.join("store/git").join(path)
        };
        // Anything live stays, a link included, unless it is this same link.
        let same = fs::read_link(&live).is_ok_and(|live| live == to);
        if fs::symlink_metadata(&live).is_ok() && !same {
            warnings.push(format!(
                "{} is kept as it is, not replaced by the backup's link to {}",
                live.display(),
                to.display()
            ));
            target.kept.push(relative.to_owned());
        } else if leads_out {
            warnings.push(not_held(&link, &to));
        }
    }
    if target.entry.colocated {
        let git = target.root.join(".git");
        restore_git(&held, &git, &target.kept, false)
            .map_err(|source| RestoreError::LivePath { path: git, source })?;
    }
    Ok(warnings)
}

/// The git directory `path`, in a repository's backup directory, is in or
/// is, and the path below it: a colocated repository's `.git`, or the
/// `store/git` of one that is not.
pub(crate) fn in_git(path: &Path) -> Option<(&'static str, &Path)> {
    ["git", "repo/store/git"]
        .into_iter()
        .find_map(|dir| Some((dir, path.strip_prefix(dir).ok()?)))
}

/// Whether `path`, below a git directory, is where git keeps the
/// repository's data: the directory itself, its object and ref stores, and
/// what says where history ends. A submodule's, under `modules`, is not: no
/// reef release wrote a link there itself, so one is the repository's own
/// layout.
pub(crate) fn holds_data(path: &Path) -> bool {
    const DATA: &[&str] = &[
        "objects",
        "refs",
        "reftable",
        "packed-refs",
        "HEAD",
        "shallow",
    ];
    path.iter()
        .next()
        .is_none_or(|top| DATA.iter().any(|data| top == *data))
}

/// Whether the link at `path`, below a git directory, is a symbolic ref, as
/// `core.preferSymlinkRefs` writes one: its text is a ref's name, which leads
/// nowhere as a path once the ref is packed, or from below `refs`. git writes
/// no `..` in one.
pub(crate) fn is_symbolic_ref(path: &Path, to: &Path) -> bool {
    to.starts_with("refs")
        && to.iter().all(|name| name != "..")
        && (path.ends_with("HEAD") || path.iter().any(|name| name == "refs"))
}

fn not_held(link: &Path, to: &Path) -> String {
    format!(
        "{} is a link to {}: the backup does not hold what is there",
        link.display(),
        to.display()
    )
}

/// `heads.json` in a repository's backup directory.
fn backup_heads(dir: &Path) -> Result<Vec<OperationIdHex>, RestoreError> {
    let path = dir.join(HEADS_FILE);
    let text = fs::read_to_string(&path).map_err(io_at(&path))?;
    let heads: Vec<String> = serde_json::from_str(&text).map_err(|source| RestoreError::Io {
        path: path.clone(),
        source: io::Error::new(io::ErrorKind::InvalidData, source),
    })?;
    Ok(heads.iter().filter_map(|head| head.parse().ok()).collect())
}

fn open_read_only(db: &Path) -> rusqlite::Result<rusqlite::Connection> {
    rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
}

/// The `user_version` of the database copy.
fn backup_schema(db: &Path) -> Result<u32, RestoreError> {
    let failed = |error: rusqlite::Error| RestoreError::Io {
        path: db.to_owned(),
        source: io::Error::other(error),
    };
    if !db.is_file() {
        return Err(RestoreError::Io {
            path: db.to_owned(),
            source: io::Error::from(io::ErrorKind::NotFound),
        });
    }
    let conn = open_read_only(db).map_err(failed)?;
    conn.pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(failed)
}

/// Step 3: the database copy at `to`, through a temporary file. An old
/// database is renamed aside with its `-wal` and `-shm`, so SQLite cannot
/// replay them over the copy and the old one still opens; its new path goes
/// on `replaced`.
fn restore_db(
    from: &Path,
    to: &Path,
    stamp: u128,
    replaced: &mut Vec<PathBuf>,
    staging: &mut Staging,
) -> Result<(), RestoreError> {
    let tmp = to.with_extension("sqlite3.restore");
    // Not written through, should a link be left there (#761).
    match fs::remove_file(&tmp) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(source) => return Err(RestoreError::Io { path: tmp, source }),
    }
    staging.0.push(tmp.clone());
    fs::copy(from, &tmp).map_err(io_at(&tmp))?;
    let aside = sibling(to, &format!("replaced-{stamp}"));
    if to.exists() {
        fs::rename(to, &aside).map_err(io_at(to))?;
        replaced.push(aside.clone());
    }
    for suffix in ["-wal", "-shm"] {
        let (mut old, mut new) = (to.as_os_str().to_owned(), aside.as_os_str().to_owned());
        old.push(suffix);
        new.push(suffix);
        match fs::rename(&old, &new) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(RestoreError::Io {
                    path: PathBuf::from(old),
                    source,
                });
            }
        }
    }
    fs::rename(&tmp, to).map_err(io_at(to))?;
    Ok(())
}

/// `path` with `.<suffix>` appended to its file name.
fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".");
    name.push(suffix);
    PathBuf::from(name)
}

/// Step 3 for one repository: its `.jj/repo` copied beside the target (with
/// `jj`), and its artifacts beside theirs. Returns the staged copies.
fn stage_repo(
    src: &Path,
    target: &Target<'_>,
    stamp: u128,
    jj: bool,
    staging: &mut Staging,
) -> Result<Staged, RestoreError> {
    let staged = jj
        .then(|| stage_jj(src, target, stamp, staging))
        .transpose()?;
    let backed_up = repo_dir(src, target.id).join(crate::artifacts::ARTIFACTS_DIR);
    let artifacts = if backed_up.is_dir() {
        let parent = target.artifacts.parent().unwrap_or(Path::new("/"));
        fs::create_dir_all(parent).map_err(io_at(parent))?;
        let copy = parent.join(format!(
            "{}.restore-{stamp}",
            crate::artifacts::ARTIFACTS_DIR
        ));
        staging.0.push(copy.clone());
        copy_tree(&backed_up, &copy, &[]).map_err(io_at(&copy))?;
        Some(copy)
    } else {
        None
    };
    Ok(Staged {
        jj: staged,
        artifacts,
    })
}

/// `.jj/repo`'s copy staged beside the target.
fn stage_jj(
    src: &Path,
    target: &Target<'_>,
    stamp: u128,
    staging: &mut Staging,
) -> Result<PathBuf, RestoreError> {
    let parent = target.jj.parent().unwrap_or(Path::new("/"));
    fs::create_dir_all(parent).map_err(io_at(parent))?;
    let staged = parent.join(format!("repo.restore-{stamp}"));
    staging.0.push(staged.clone());
    copy_tree(&repo_dir(src, target.id).join("repo"), &staged, &[]).map_err(io_at(&staged))?;
    // The staged `.jj/repo` replaces the live one whole, so what is kept of a
    // `store/git` goes into it.
    for path in &target.kept {
        let Ok(path) = path.strip_prefix("repo") else {
            continue;
        };
        let into = staged.join(path);
        let live = target.jj.join(path);
        fs::remove_file(&into)
            .and_then(|()| copy_as_is(&live, &into))
            .map_err(io_at(&live))?;
    }
    // The copied store/type says which backend the repository uses; a
    // Reef-backend repository holds every object local only (on_store 0)
    // after a restore, so nothing is evicted and no local work is lost
    // (ADR 0128 decision 11). Clear it on the staged copy before any swap,
    // so a failure here leaves the live repository untouched.
    if crate::repo::read_store_type(&staged) == Some(BackendKind::Reef) {
        let reef_dir = staged.join("store/reef");
        if let Err(error) = Repo::clear_reef_on_store(&reef_dir) {
            let _ = crate::backend::fs_util::remove_all(&staged);
            return Err(RestoreError::Io {
                path: reef_dir,
                source: io::Error::other(error),
            });
        }
    }
    Ok(staged)
}

/// Copies the file, link or directory `from` to `to`, which does not exist,
/// with all that is in it: lock and temporary files too, and each
/// directory's mode. Sockets, FIFOs and devices are left out.
fn copy_as_is(from: &Path, to: &Path) -> io::Result<()> {
    let mut directories = Vec::new();
    for entry in walkdir::WalkDir::new(from).follow_root_links(false) {
        let entry = entry?;
        let at = match entry.path().strip_prefix(from) {
            Ok(rest) if !rest.as_os_str().is_empty() => to.join(rest),
            _ => to.to_owned(),
        };
        let kind = entry.file_type();
        if kind.is_dir() {
            fs::create_dir(&at)?;
            directories.push((at, entry.metadata()?));
        } else if kind.is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(entry.path())?, &at)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), &at)?;
            restore_mtime(&at, &entry.metadata()?)?;
        }
    }
    // Last, and the deepest first: one that cannot be written takes no more.
    for (at, metadata) in directories.into_iter().rev() {
        fs::set_permissions(at, metadata.permissions())?;
    }
    Ok(())
}

/// Step 4 for one repository: each staged copy renamed into place, a live
/// `.jj/repo` or artifacts directory renamed aside (onto `replaced`) first;
/// then a colocated repository's `.git`. Returns [`RestoreReport::damaged`]'s part.
fn swap_repo(
    src: &Path,
    target: &Target<'_>,
    staged: &Staged,
    stamp: u128,
    replaced: &mut Vec<PathBuf>,
) -> Result<Vec<PathBuf>, RestoreError> {
    let mut swap = |from: &Path, to: &Path| -> Result<(), RestoreError> {
        // A link to nothing is in the way too.
        if fs::symlink_metadata(to).is_ok() {
            let aside = sibling(to, &format!("replaced-{stamp}"));
            fs::rename(to, &aside).map_err(io_at(to))?;
            replaced.push(aside);
        }
        fs::rename(from, to).map_err(io_at(to))
    };
    if let Some(jj) = &staged.jj {
        swap(jj, &target.jj)?;
    }
    if let Some(artifacts) = &staged.artifacts {
        swap(artifacts, &target.artifacts)?;
    }
    let mut damaged = Vec::new();
    if target.entry.colocated {
        let git = target.root.join(".git");
        damaged = restore_git(&repo_dir(src, target.id), &git, &target.kept, true)
            .map_err(io_at(&git))?;
    }
    tracing::debug!(repo = %target.id, path = %target.jj.display(), "repository restored");
    Ok(damaged)
}

/// A colocated repository's `.git` from `held`, its backup directory:
/// created whole if missing (without git's index, which jj's next colocated
/// command writes); otherwise the copy's objects added (existing ones kept,
/// none removed) and everything else of the copy (loose refs, `packed-refs`,
/// `HEAD`, `config`) written over, except the links in `kept`. Loose refs the
/// copy lacks are left alone; a ref only in the live `packed-refs` is replaced
/// with the copy's file. Without `write`, nothing is changed. Returns the copy's files
/// that are damaged ([`Existing::Repair`]) and so not restored.
fn restore_git(held: &Path, to: &Path, kept: &[PathBuf], write: bool) -> io::Result<Vec<PathBuf>> {
    let from = held.join("git");
    #[cfg(feature = "testing")]
    if write {
        crate::testing::before_copy(&from);
    }
    // A backup gone by now copies nothing here: the restore looks for it again at its end.
    if !from.is_dir() {
        return Ok(Vec::new());
    }
    let kept: Vec<&Path> = kept
        .iter()
        .filter_map(|path| path.strip_prefix("git").ok())
        .collect();
    if !to.exists() {
        walk_copy(&from, to, &[], &kept, Existing::Replace, write)?;
        return Ok(Vec::new());
    }
    // `kept` names paths below `from`, none of them below `objects`: matched
    // there, a kept `info` would also leave out `objects/info`.
    let objects = from.join("objects");
    let copied = walk_copy(
        &objects,
        &to.join("objects"),
        &[],
        &[],
        Existing::Repair,
        write,
    )?;
    walk_copy(&from, to, &["objects"], &kept, Existing::Replace, write)?;
    let damaged = copied.damaged.iter().map(|path| objects.join(path));
    Ok(damaged.collect())
}

fn parse_rfc3339(text: &str) -> Option<Timestamp> {
    OffsetDateTime::parse(text, &Rfc3339)
        .ok()
        .map(Timestamp::from)
}
