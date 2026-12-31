//! Local backup (R1.18, ADR 0020): a consistent copy of the daemon's
//! authoritative state, its SQLite database and each repository's jj state,
//! taken while agents keep writing.
//!
//! # Layout
//!
//! ```text
//! <dest>/manifest.json            written first, rewritten with `complete` last
//! <dest>/reef.sqlite3             SQLite's online backup of the whole database
//! <dest>/repos/<id>/artifacts/    the stored artifacts, `sha256/` (R3.02)
//! <dest>/repos/<id>/repo/         `.jj/repo` without the index's contents
//! <dest>/repos/<id>/git/          a colocated repository's `.git`, without
//!                                 `index`, `logs/`, `hooks/`, and `*.lock`
//! <dest>/repos/<id>/heads.json    the operation heads, last
//! ```
//!
//! A repository that cannot be read, or whose copy lacks what a restore
//! opens, is left out: its directory is removed, the manifest names it in
//! `missing` (and takes version 2), and [`run`] fails with
//! [`BackupError::Partial`] after the rest is written. So is one whose `.jj/repo` or git
//! directory is moved, replaced or removed while it is copied. A failure of the
//! destination, the disk, or the database copy stops the whole backup.
//! Sockets, FIFOs and devices are not copied.
//!
//! The git directory is the one `store/git_target` names when the backup reads it. One
//! elsewhere is not copied, nor are the object directories a repository borrows from:
//! the manifest's `left_out` names them. A repository whose `git_target` names a
//! `gitdir:` file is `missing`.
//!
//! `repo/` is a `.jj/repo` jj can open as it is: its `index/` holds only its
//! `type` file and empty directories, which jj rebuilds into on first load,
//! and its heads directory ([`op_heads_dir`]) the heads of `heads.json`.
//!
//! # Order
//!
//! The caller holds the maintenance lock. Then:
//!
//! 1. `meta.last_backup_started_at = now`.
//! 2. SQLite: a passive WAL checkpoint, then the online backup from a second
//!    connection to the database file, `backup.sqlite_pages_per_step` pages
//!    a step. Heartbeats go on meanwhile; SQLite restarts a step whose pages
//!    changed.
//! 3. Per repository, first its stored artifacts (R3.02, ADR 0056):
//!    `repos/<id>/artifacts/sha256/` into `artifacts/`, partial uploads left
//!    out. GC, the only thing that deletes genuine artifacts, cannot run
//!    while the backup holds the maintenance lock, so every stored row of
//!    the database copy has its file here; files stored after step 2 are
//!    harmless extras the restored daemon's GC removes. Two other deletions
//!    can still race the copy: a damaged read's quarantine, which removes
//!    only bytes that already fail their digest (the restored daemon's tidy
//!    makes such a row a tombstone), and `ForgetRepository`, which deletes
//!    the repository whole. Then the immutable
//!    operation and view files and the git
//!    backend's extra-metadata tables are copied; then, with the
//!    repository thread paused (the "write lock held briefly"), the op
//!    heads and the extra-metadata heads are read, and the immutable files
//!    written since, the workspace and submodule stores, and every `type`
//!    file are copied. Reading heads before the files they reach makes the
//!    copy consistent even against a `jj` CLI writing outside the pause.
//!    The pause copies what was written since the first pass, and lists
//!    (without copying) the rest; it is never proportional to the object
//!    count.
//! 4. Without the pause: the git repository `store/git_target` names
//!    (`store/git`, or a colocated `.git`), refs first and objects after, so
//!    every copied ref names a copied object, mtimes preserved so R1.17's
//!    `git gc --prune` sees the same ages after a restore. Objects written
//!    meanwhile are harmless extras: jj writes objects before the operations
//!    naming them.
//! 5. The heads read at step 3 into `repo/` and `heads.json`. After every
//!    repository, every file and directory of the backup is synced, then
//!    the manifest again with `complete: true` and synced too (`seal`),
//!    if `dest` is still the directory the backup began in, and
//!    `meta.last_backup_at = now`, which R1.17's GC reads. A partial backup
//!    sets it too, since it only widens what GC keeps.

use std::collections::BTreeSet;
use std::error::Error;
use std::ffi::OsStr;
use std::fs::{self, Metadata};
use std::io::{self, BufRead as _, Read as _, Seek as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use reef_api::v1::{BackupResponse, BackupStep};
use reef_lib::error::{Classify, ErrorChain, ErrorKind, classify_by_source};
use reef_lib::jj::{
    BackendKind, JJ_LIB_VERSION, OperationIdHex, index_dir, op_heads_dir, op_store_dir,
};
use reef_lib::telemetry::elapsed_ms;
use tokio::sync::mpsc;

use crate::backend::fs_util::restore_mtime;
use crate::daemon::{AppState, PrivateDirError};
use crate::db::{DbError, META_DAEMON_INSTANCE_ID, META_LAST_BACKUP_AT};
use crate::error::{Advice, Advise};
use crate::model::{RepoId, RepositoryRecord, Timestamp};
use crate::repo::RepoThreadError;

pub use reef_client::backup::{
    MANIFEST_FILE, MANIFEST_VERSION, MANIFEST_VERSION_PARTIAL, Manifest, ManifestError,
    MissingRepo, RepoManifest, SqliteManifest,
};

/// The database copy's file name.
pub const SQLITE_FILE: &str = "reef.sqlite3";
/// The operation heads' file name, in each repository's directory.
pub const HEADS_FILE: &str = "heads.json";
/// `meta` key of when the last backup began, as decimal unix milliseconds.
pub const META_LAST_BACKUP_STARTED_AT: &str = "last_backup_started_at";

/// The directories of a jj repository's index, created empty in a copy so
/// jj can rebuild into them.
pub const INDEX_DIRS: &[&str] = &["op_links", "segments", "changed_paths"];

/// Top-level entries of a `.git` a backup leaves out: git's own index,
/// reflogs, and hooks are not the repository's history.
const GIT_SKIP: &[&str] = &["index", "logs", "hooks"];

/// Milliseconds the online backup waits between steps.
const SQLITE_STEP_PAUSE: Duration = Duration::from_millis(10);

/// Writes `<dir>/manifest.json` through a temporary file, so a crash
/// leaves the previous manifest whole.
fn write_manifest(manifest: &Manifest, dir: &Path) -> Result<(), BackupError> {
    let path = dir.join(MANIFEST_FILE);
    let tmp = dir.join(format!("{MANIFEST_FILE}.tmp"));
    let text = serde_json::to_string_pretty(manifest).map_err(BackupError::Encode)?;
    fs::write(&tmp, format!("{text}\n")).map_err(io_at(&tmp))?;
    fs::rename(&tmp, &path).map_err(io_at(&path))
}

impl Advise for ManifestError {
    fn advice(&self) -> Option<Advice> {
        match self {
            Self::Read { source, .. } if source.kind() == io::ErrorKind::NotFound => Some(
                Advice::hint("Name the directory `reef backup` wrote; it holds manifest.json."),
            ),
            _ => None,
        }
    }
}

/// Failure of a backup.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum BackupError {
    /// The destination is not an absolute path.
    #[error("{} is not an absolute path", .0.display())]
    NotAbsolute(PathBuf),
    /// The destination exists and is not an empty directory.
    #[error("{} exists and is not empty", .0.display())]
    DestNotEmpty(PathBuf),
    /// The destination is inside the state directory.
    #[error("{} is inside the daemon's state directory", .0.display())]
    DestInStateDir(PathBuf),
    /// The destination is an empty directory another user owns (RX.01,
    /// S-01).
    #[error("{} is owned by uid {uid}, not by uid {euid}, which runs the daemon", path.display())]
    DestNotOwned {
        /// The destination.
        path: PathBuf,
        /// Its owner.
        uid: u32,
        /// The daemon's effective uid.
        euid: u32,
    },
    /// Another maintenance task holds the lock.
    #[error(transparent)]
    Busy(#[from] super::Busy),
    /// A file could not be read or written.
    #[error("copy {}", path.display())]
    Io {
        /// The path.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
    /// SQLite's online backup failed.
    #[error("back up the database")]
    Sqlite(#[source] rusqlite::Error),
    /// The database failed.
    #[error(transparent)]
    Db(#[from] DbError),
    /// A repository thread could not be paused.
    #[error(transparent)]
    RepoThread(#[from] RepoThreadError),
    /// The manifest could not be encoded.
    #[error("encode the manifest")]
    Encode(#[source] serde_json::Error),
    /// A blocking task panicked.
    #[error("a backup task failed")]
    Task(#[from] tokio::task::JoinError),
    /// The backup finished without some repositories.
    #[error(
        "partial backup, repositories not copied: {}; {} names each one and why",
        .missing.len(),
        .dest.join(MANIFEST_FILE).display()
    )]
    Partial {
        /// The backup's directory, complete but for `missing`.
        dest: PathBuf,
        /// What it could not copy.
        missing: Vec<MissingRepo>,
    },
    /// The destination was moved, unmounted or replaced under the backup.
    #[error("{} is no longer the directory this backup began in, with its database", .0.display())]
    DestinationLost(PathBuf),
    /// A Reef-backend repository's object cache was in use.
    #[error("repository {repo}'s object cache is busy; run the backup again")]
    CacheBusy {
        /// The repository.
        repo: RepoId,
        /// The underlying error.
        #[source]
        source: Box<dyn Error + Send + Sync>,
    },
}

impl Classify for BackupError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::NotAbsolute(_) | Self::DestInStateDir(_) => ErrorKind::InvalidArgument,
            Self::DestNotEmpty(_) => ErrorKind::AlreadyExists,
            Self::DestNotOwned { .. } => ErrorKind::PermissionDenied,
            Self::Busy(error) => error.kind(),
            Self::Io { source, .. } => classify_by_source(source),
            Self::Sqlite(_) | Self::Partial { .. } | Self::DestinationLost(_) => ErrorKind::Io,
            Self::CacheBusy { .. } => ErrorKind::Unavailable,
            Self::Db(error) => error.kind(),
            Self::RepoThread(error) => error.kind(),
            Self::Encode(_) | Self::Task(_) => ErrorKind::Internal,
        }
    }
}

impl Advise for BackupError {
    fn advice(&self) -> Option<Advice> {
        match self {
            Self::DestNotEmpty(_) => Some(Advice::hint(
                "Name a new directory, or an empty one; a backup never overwrites another.",
            )),
            Self::DestNotOwned { .. } => Some(Advice::hint(
                "Name a new directory, or an empty one the daemon's user owns; a backup is private to that user.",
            )),
            Self::Db(error) => error.advice(),
            Self::DestinationLost(_) => Some(Advice::hint(
                "It was moved, unmounted or replaced while the backup ran; back up again.",
            )),
            Self::CacheBusy { .. } => Some(Advice::hint("Back up again, into a new directory.")),
            Self::Partial { .. } => Some(Advice::hint(
                "Keep your last full backup. Repair each repository named, or drop it with `reef repo forget`, then back up again.",
            )),
            _ => None,
        }
    }
}

fn io_at(path: &Path) -> impl FnOnce(io::Error) -> BackupError + use<> {
    let path = path.to_owned();
    move |source| BackupError::Io { path, source }
}

/// A directory held open from the start of its use, so that no other can take its inode.
pub(crate) struct Held {
    path: PathBuf,
    began: fs::File,
}

impl Held {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt as _;
        let began = fs::OpenOptions::new()
            .read(true)
            // Opening a FIFO would otherwise wait for a writer.
            .custom_flags(libc::O_NONBLOCK)
            .open(path)?;
        Ok(Self {
            path: path.to_owned(),
            began,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Whether the path still names the directory held.
    pub(crate) fn is_in_place(&self) -> bool {
        match (self.began.metadata(), fs::metadata(&self.path)) {
            (Ok(began), Ok(now)) => (began.dev(), began.ino()) == (now.dev(), now.ino()),
            _ => false,
        }
    }
}

/// The directory a backup writes.
struct Destination(Held);

impl Destination {
    fn open(path: &Path) -> Result<Self, BackupError> {
        Held::open(path).map(Self).map_err(io_at(path))
    }

    fn path(&self) -> &Path {
        &self.0.path
    }

    /// Fails unless the path still names the directory the backup began in,
    /// and the database is in it.
    fn check(&self) -> Result<(), BackupError> {
        if self.0.is_in_place() && self.path().join(SQLITE_FILE).is_file() {
            Ok(())
        } else {
            Err(BackupError::DestinationLost(self.path().to_owned()))
        }
    }
}

/// What a backup asks of the drive, apart so that a test can record the
/// order.
trait Disk {
    /// `fsync(2)` on the file or directory at `path`. On macOS this hands it
    /// to the drive without flushing the drive's cache, which
    /// [`fs::File::sync_all`] also does there; on Linux it flushes too.
    fn fsync(&self, path: &Path) -> Result<(), BackupError>;

    /// Flushes the drive's cache through the directory at `path`. A
    /// filesystem that cannot, a network share for one, has only the
    /// `fsync`s already done.
    fn flush(&self, path: &Path) -> Result<(), BackupError>;
}

struct Drive;

impl Disk for Drive {
    fn fsync(&self, path: &Path) -> Result<(), BackupError> {
        let file = fs::File::open(path).map_err(io_at(path))?;
        #[allow(
            unsafe_code,
            reason = "fsync(2) on a descriptor borrowed from an open file"
        )]
        // SAFETY: the descriptor is open for the whole call.
        let result = unsafe { libc::fsync(file.as_raw_fd()) };
        if result == 0 {
            Ok(())
        } else {
            Err(io_at(path)(io::Error::last_os_error()))
        }
    }

    fn flush(&self, path: &Path) -> Result<(), BackupError> {
        match fs::File::open(path).and_then(|file| file.sync_all()) {
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(libc::ENOTSUP | libc::ENOTTY | libc::EINVAL)
                ) =>
            {
                tracing::warn!(path = %path.display(), %error, "the drive cannot be flushed");
                Ok(())
            }
            result => result.map_err(io_at(path)),
        }
    }
}

/// Marks the manifest complete and writes it once everything in `dest` is on
/// disk, returning once the manifest is too.
fn seal(
    disk: &impl Disk,
    mut manifest: Manifest,
    dest: &Destination,
) -> Result<Manifest, BackupError> {
    dest.check()?;
    sync_tree(disk, dest.path())?;
    dest.check()?;
    manifest.complete = true;
    write_manifest(&manifest, dest.path())?;
    disk.fsync(&dest.path().join(MANIFEST_FILE))?;
    disk.fsync(dest.path())?;
    disk.flush(dest.path())?;
    Ok(manifest)
}

/// Syncs every file and directory under `dest`. Each gets a plain
/// [`Disk::fsync`] and one [`Disk::flush`] covers them all: on macOS flushing
/// the drive for each file takes milliseconds apiece.
fn sync_tree(disk: &impl Disk, dest: &Path) -> Result<(), BackupError> {
    let dest = fs::canonicalize(dest).map_err(io_at(dest))?;
    for entry in walkdir::WalkDir::new(&dest) {
        let entry = entry.map_err(|error| BackupError::Io {
            path: dest.clone(),
            source: error.into(),
        })?;
        // A symlink is only its name, which its directory's sync covers.
        if !entry.file_type().is_symlink() {
            disk.fsync(entry.path())?;
        }
    }
    disk.flush(&dest)
}

/// Syncs the names of `dest` and the parents made with it, up to `existing`,
/// the nearest one there was. A parent that may be entered and written to but
/// not read cannot be opened for this; the backup goes on.
fn sync_new_parents(
    disk: &impl Disk,
    dest: &Path,
    existing: Option<&Path>,
) -> Result<(), BackupError> {
    for parent in dest.ancestors().skip(1) {
        match disk.fsync(parent) {
            Err(BackupError::Io { source, .. })
                if source.kind() == io::ErrorKind::PermissionDenied =>
            {
                tracing::warn!(path = %parent.display(), error = %source, "cannot sync");
            }
            result => result?,
        }
        if Some(parent) == existing {
            break;
        }
    }
    Ok(())
}

/// Why one repository's copy stopped. A [`BackupError`] is the backup's own
/// unless it is built with [`unreadable`].
enum Failure {
    /// The repository could not be read: the backup goes on without it.
    Repository(String),
    /// The backup cannot go on.
    Backup(BackupError),
}

impl<E: Into<BackupError>> From<E> for Failure {
    fn from(error: E) -> Self {
        Self::Backup(error.into())
    }
}

/// What a repository thread that cannot serve the backup means: one that
/// panicked is that repository's failure; one closing, the daemon's, which
/// may be stopping.
fn thread_failure(error: RepoThreadError) -> Failure {
    match error {
        RepoThreadError::Closed { .. } => Failure::from(error),
        RepoThreadError::Panicked { .. } => Failure::Repository(error.to_string()),
    }
}

/// Why the copy of repository `repo`'s Reef cache, from `store` to `dest`,
/// failed; `busy` says another operation held the cache.
fn cache_failure(
    repo: RepoId,
    store: &Path,
    dest: &Path,
    busy: bool,
    error: impl Error + Send + Sync + 'static,
) -> Failure {
    if busy {
        Failure::Backup(BackupError::CacheBusy {
            repo,
            source: Box::new(error),
        })
    } else if io_or_sqlite(&error) {
        // An I/O or SQLite error does not say which side failed, so only the
        // cache's own findings are the repository's.
        Failure::Backup(BackupError::Io {
            path: dest.to_owned(),
            source: io::Error::other(error),
        })
    } else {
        unreadable(store, error)
    }
}

/// The failure to read `path`, part of the repository being copied.
fn unreadable(path: &Path, error: impl Error + Send + Sync + 'static) -> Failure {
    if out_of_resources(&error) {
        return Failure::Backup(BackupError::Io {
            path: path.to_owned(),
            source: io::Error::other(error),
        });
    }
    Failure::Repository(format!("{}: {}", path.display(), ErrorChain(&error)))
}

/// Whether `error` comes from a full disk or an exhausted process, which no
/// one repository is to blame for.
fn out_of_resources(error: &(dyn Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(error) = current {
        let io = error.downcast_ref::<io::Error>();
        if let Some(io) = io {
            let exhausted = matches!(
                io.kind(),
                io::ErrorKind::StorageFull
                    | io::ErrorKind::QuotaExceeded
                    | io::ErrorKind::OutOfMemory
            ) || matches!(io.raw_os_error(), Some(libc::EMFILE | libc::ENFILE));
            if exhausted {
                return true;
            }
        }
        if let Some(rusqlite::Error::SqliteFailure(failure, _)) =
            error.downcast_ref::<rusqlite::Error>()
            && failure.code == rusqlite::ErrorCode::DiskFull
        {
            return true;
        }
        // An `io::Error`'s source skips the error it wraps.
        current = match io.and_then(io::Error::get_ref) {
            Some(wrapped) => Some(wrapped),
            None => error.source(),
        };
    }
    false
}

/// Runs a backup of every registered repository, or of `repo` (the
/// database is copied whole either way), into `dest`, which must be absolute
/// and new or an empty directory; see the module docs. Sends progress on
/// `progress` (a closed receiver is ignored). The caller holds the
/// maintenance lock.
pub async fn run(
    state: &AppState,
    dest: &Path,
    repo: Option<RepoId>,
    progress: mpsc::Sender<BackupResponse>,
) -> Result<Manifest, BackupError> {
    let begun = Instant::now();
    prepare_dest(state, dest)?;
    let destination = Destination::open(dest)?;
    let report = |step: BackupStep, repo: Option<RepoId>, files: u64, bytes: u64| {
        let message = BackupResponse {
            repo_id: repo.map(|id| id.as_hex()).unwrap_or_default(),
            step: step.into(),
            files,
            bytes,
            manifest_path: String::new(),
        };
        // Progress is best effort: a client that stopped reading does not
        // stop the backup.
        let _ = progress.try_send(message);
    };
    let records: Vec<RepositoryRecord> = match repo {
        Some(id) => vec![state.db.repository(id)?],
        None => state.db.repositories()?,
    };

    // 1.
    let started = Timestamp::now();
    state
        .db
        .set_meta(META_LAST_BACKUP_STARTED_AT, &started.0.to_string())?;
    let mut manifest = Manifest {
        version: MANIFEST_VERSION,
        created_at: started.to_rfc3339(),
        daemon_instance_id: state.db.meta(META_DAEMON_INSTANCE_ID)?.unwrap_or_default(),
        reef_version: env!("CARGO_PKG_VERSION").to_owned(),
        jj_lib_version: JJ_LIB_VERSION.to_owned(),
        state_dir: state.config.paths.state_dir.clone(),
        repos: Vec::new(),
        missing: Vec::new(),
        sqlite: SqliteManifest { pages: 0, bytes: 0 },
        complete: false,
    };
    write_manifest(&manifest, dest)?;

    // 2.
    super::quiesce::checkpoint(state, "PASSIVE");
    let sqlite = {
        let (db, to) = (state.config.paths.db.clone(), dest.join(SQLITE_FILE));
        let pages = state.config.file.backup.sqlite_pages_per_step;
        tokio::task::spawn_blocking(move || backup_sqlite(&db, &to, pages)).await??
    };
    report(BackupStep::Sqlite, None, 1, sqlite.bytes);
    manifest.sqlite = sqlite;

    // 3. and 4., per repository.
    let mut heads = Vec::with_capacity(records.len());
    for record in &records {
        match backup_repo(state, record, dest, &report).await {
            Ok((entry, repo_heads)) => {
                manifest.repos.push(entry);
                heads.push((record.id, repo_heads));
            }
            // A destination that went away explains whatever failed on it.
            Err(Failure::Backup(error)) => return Err(destination.check().err().unwrap_or(error)),
            Err(Failure::Repository(error)) => {
                let left_out = leave_out(&destination, record, error)?;
                manifest.missing.push(left_out);
            }
        }
    }

    name_held_git(&mut manifest.repos);

    // 5.
    for (id, repo_heads) in heads {
        let (root, dir) = (dest.to_owned(), repo_dir(dest, id));
        tokio::task::spawn_blocking(move || repo_heads.write(&root, &dir)).await??;
        report(BackupStep::Heads, Some(id), 0, 0);
    }
    if !manifest.missing.is_empty() {
        manifest.version = MANIFEST_VERSION_PARTIAL;
    }
    let manifest =
        tokio::task::spawn_blocking(move || seal(&Drive, manifest, &destination)).await??;
    let finished = Timestamp::now();
    state
        .db
        .set_meta(META_LAST_BACKUP_AT, &finished.0.to_string())?;
    tracing::info!(
        dest = %dest.display(),
        repo_count = manifest.repos.len(),
        missing_count = manifest.missing.len(),
        sqlite_bytes = manifest.sqlite.bytes,
        files = manifest.repos.iter().map(|repo| repo.files).sum::<u64>(),
        bytes = manifest.repos.iter().map(|repo| repo.bytes).sum::<u64>(),
        elapsed_ms = elapsed_ms(begun),
        "backup finished"
    );
    if !manifest.missing.is_empty() {
        return Err(BackupError::Partial {
            dest: dest.to_owned(),
            missing: manifest.missing,
        });
    }
    Ok(manifest)
}

/// An entry whose git directory is the `.git` another entry holds says so instead of
/// listing it as left out (#773).
fn name_held_git(repos: &mut [RepoManifest]) {
    let held: Vec<(PathBuf, String)> = repos
        .iter()
        .filter(|repo| repo.colocated)
        .filter_map(|repo| {
            let git = fs::canonicalize(repo.root.join(".git")).ok()?;
            Some((git, repo.id.clone()))
        })
        .collect();
    for repo in repos {
        for (git, holder) in &held {
            if let Some(at) = repo.left_out.iter().position(|path| path == git) {
                repo.left_out.remove(at);
                repo.git_in = Some(holder.clone());
            }
        }
    }
}

/// Removes what was copied of a repository that failed, and returns its
/// entry in `missing`.
fn leave_out(
    destination: &Destination,
    record: &RepositoryRecord,
    error: String,
) -> Result<MissingRepo, BackupError> {
    // A repository is not blamed for a destination that went away.
    destination.check()?;
    tracing::error!(repo = %record.id, %error, "repository not backed up");
    let dir = repo_dir(destination.path(), record.id);
    match crate::backend::fs_util::remove_all(&dir) {
        Err(source) if source.kind() != io::ErrorKind::NotFound => {
            Err(BackupError::Io { path: dir, source })
        }
        _ => Ok(MissingRepo {
            id: record.id.as_hex(),
            root: record.root.clone(),
            error,
        }),
    }
}

/// `<dest>/repos/<id>`.
pub fn repo_dir(dest: &Path, id: RepoId) -> PathBuf {
    dest.join("repos").join(id.as_hex())
}

/// Checks the destination and creates it (`0700`): absolute, outside the
/// state directory, and new or an empty directory, which must be the
/// daemon's user's and is `chmod`ed `0700` (RX.01, S-01). [`run`] does this
/// itself; `Maintenance.Backup` also does it before answering, so a bad
/// destination is the RPC's status rather than its stream's first item.
pub fn prepare_dest(state: &AppState, dest: &Path) -> Result<(), BackupError> {
    if !dest.is_absolute() {
        return Err(BackupError::NotAbsolute(dest.to_owned()));
    }
    let state_dir = &state.config.paths.state_dir;
    let canonical = |path: &Path| fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    // The destination may not exist yet: compare its nearest existing
    // ancestor's canonical path, with the rest appended.
    let resolved = dest
        .ancestors()
        .find(|ancestor| ancestor.exists())
        .map_or_else(
            || dest.to_owned(),
            |ancestor| {
                canonical(ancestor).join(dest.strip_prefix(ancestor).unwrap_or(Path::new("")))
            },
        );
    if resolved.starts_with(canonical(state_dir)) {
        return Err(BackupError::DestInStateDir(dest.to_owned()));
    }
    match fs::read_dir(dest) {
        Ok(mut entries) => {
            if entries.next().is_some() {
                return Err(BackupError::DestNotEmpty(dest.to_owned()));
            }
            match crate::daemon::ensure_private_dir(dest, false) {
                Ok(Some(mode)) => crate::daemon::log_tightened(dest, mode),
                Ok(None) => {}
                Err(PrivateDirError::NotOwned { path, uid, euid }) => {
                    return Err(BackupError::DestNotOwned { path, uid, euid });
                }
                Err(PrivateDirError::Io { path, source }) => {
                    return Err(BackupError::Io { path, source });
                }
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            use std::os::unix::fs::DirBuilderExt as _;
            let existing = dest.ancestors().find(|ancestor| ancestor.exists());
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dest)
                .map_err(io_at(dest))?;
            // Each new directory's name is in its parent. `seal` flushes the
            // drive.
            sync_new_parents(&Drive, dest, existing)
        }
        Err(error) if error.kind() == io::ErrorKind::NotADirectory => {
            Err(BackupError::DestNotEmpty(dest.to_owned()))
        }
        Err(source) => Err(BackupError::Io {
            path: dest.to_owned(),
            source,
        }),
    }
}

/// Step 2: SQLite's online backup of `db` into the new file `to`, from a
/// connection of its own.
fn backup_sqlite(db: &Path, to: &Path, pages_per_step: u32) -> Result<SqliteManifest, BackupError> {
    use rusqlite::{Connection, OpenFlags};
    let source = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(BackupError::Sqlite)?;
    source
        .busy_timeout(Duration::from_secs(5))
        .map_err(BackupError::Sqlite)?;
    // Private whatever the umask (RX.01, S-01).
    crate::db::private_file(to).map_err(io_at(to))?;
    let mut dest = Connection::open(to).map_err(BackupError::Sqlite)?;
    {
        let backup =
            rusqlite::backup::Backup::new(&source, &mut dest).map_err(BackupError::Sqlite)?;
        let pages = i32::try_from(pages_per_step.max(1)).unwrap_or(i32::MAX);
        backup
            .run_to_completion(pages, SQLITE_STEP_PAUSE, None)
            .map_err(BackupError::Sqlite)?;
    }
    let pages: i64 = dest
        .pragma_query_value(None, "page_count", |row| row.get(0))
        .map_err(BackupError::Sqlite)?;
    let pages = u64::try_from(pages).unwrap_or(0);
    drop(dest);
    let bytes = fs::metadata(to).map_err(io_at(to))?.len();
    Ok(SqliteManifest { pages, bytes })
}

/// The heads step 3 read, written at step 5.
struct RepoHeads {
    /// Where the heads go under `repo/` ([`op_heads_dir`]).
    dir: &'static str,
    op_heads: Vec<String>,
    /// The git backend's `store/extra/heads/` file names, if it has any.
    extra_heads: Option<Vec<String>>,
}

impl RepoHeads {
    /// Writes `repo/<heads dir>/<id>` (and `repo/store/extra/heads/`)
    /// files, then `heads.json`.
    fn write(&self, dest: &Path, dir: &Path) -> Result<(), BackupError> {
        let repo = dir.join("repo");
        let write_names = |at: &Path, names: &[String]| -> Result<(), BackupError> {
            make_dirs(Some(dest), at).map_err(io_at(at))?;
            for name in names {
                let path = at.join(name);
                fs::write(&path, b"").map_err(io_at(&path))?;
            }
            Ok(())
        };
        write_names(&repo.join(self.dir), &self.op_heads)?;
        if let Some(extra) = &self.extra_heads {
            write_names(&repo.join("store/extra/heads"), extra)?;
        }
        let path = dir.join(HEADS_FILE);
        let text = serde_json::to_string(&self.op_heads).map_err(BackupError::Encode)?;
        fs::write(&path, format!("{text}\n")).map_err(io_at(&path))
    }
}

/// Where the git directory of a git store is, as a backup treats it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GitPlace {
    /// `<root>/.git`: copied to `git/`.
    Colocated,
    /// `.jj/repo/store/git`: copied with `repo/`.
    Internal,
    /// Elsewhere: not copied.
    Outside,
}

/// The git directory `store/git_target` names when the backup reads it, which
/// `jj git colocation` changes after the repository is registered.
#[derive(Clone, Debug)]
struct GitDir {
    /// What `store/git_target` holds.
    target: Vec<u8>,
    place: GitPlace,
    /// The directory; one elsewhere by its canonical path.
    path: PathBuf,
}

impl GitDir {
    fn read(root: &Path, jj: &Path) -> Result<Self, Failure> {
        let file = jj.join("store/git_target");
        let target = fs::read(&file).map_err(|error| unreadable(&file, error))?;
        // As jj resolves it.
        let named = jj.join("store").join(OsStr::from_bytes(&target));
        let real = fs::canonicalize(&named)
            .map_err(|error| unreadable(&lexical(&named).join("objects"), error))?;
        if real.is_file() {
            return Err(Failure::Repository(format!(
                "{}: not a directory. A git worktree or submodule, whose `.git` is a `gitdir:` file, is not backed up",
                lexical(&named).display()
            )));
        }
        let is = |dir: &Path| fs::canonicalize(dir).is_ok_and(|dir| dir == real);
        // `store/git` named is copied as `store/git`, even where a `.git` links to it: a
        // restore into an empty place makes what `git_target` names.
        let internal = jj.join("store/git");
        let (place, path) = if lexical(&named) != internal && is(&root.join(".git")) {
            (GitPlace::Colocated, root.join(".git"))
        } else if is(&internal) {
            (GitPlace::Internal, internal)
        } else {
            (GitPlace::Outside, real)
        };
        Ok(Self {
            target,
            place,
            path,
        })
    }

    /// Where its copy goes under `dir`, one repository's directory of the backup; one
    /// elsewhere has none.
    fn copy_in(&self, dir: &Path) -> Option<PathBuf> {
        match self.place {
            GitPlace::Colocated => Some(dir.join("git")),
            GitPlace::Internal => Some(dir.join("repo/store/git")),
            GitPlace::Outside => None,
        }
    }
}

/// `path` with each `..` taking the name before it, for an error to name a path that is not
/// there.
pub(crate) fn lexical(path: &Path) -> PathBuf {
    let mut plain = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::ParentDir => {
                plain.pop();
            }
            part => plain.push(part),
        }
    }
    plain
}

/// What one repository is copied from, held from the start.
struct Sources {
    /// `.jj/repo`, and the git directory of a git store.
    held: Vec<Held>,
    /// The git store's directory; a Reef repository has none.
    git: Option<GitDir>,
}

impl Sources {
    fn open(root: &Path, jj: &Path, backend: Option<BackendKind>) -> Result<Self, Failure> {
        let open = |path: &Path| Held::open(path).map_err(|error| unreadable(path, error));
        let mut held = vec![open(jj)?];
        // Without the store type, which objects to copy cannot be told.
        let Some(backend) = backend else {
            return Err(Failure::Repository(format!(
                "{}: missing, unreadable or not a store type Reef has",
                jj.join("store/type").display()
            )));
        };
        let git = match backend {
            BackendKind::Git => Some(GitDir::read(root, jj)?),
            BackendKind::Reef => None,
        };
        if let Some(git) = &git {
            held.push(open(&git.path)?);
        }
        Ok(Self { held, git })
    }

    /// Fails unless each path still names the directory the copy began on: the walk takes
    /// what went away for files removed meanwhile.
    fn check(&self) -> Result<(), Failure> {
        match self.held.iter().find(|held| !held.is_in_place()) {
            None => Ok(()),
            Some(held) => Err(Failure::Repository(format!(
                "{}: moved, replaced or removed while it was backed up",
                held.path.display()
            ))),
        }
    }
}

/// Steps 3 and 4 for one repository. One whose directories are no longer where the copy
/// began is missing for that, whatever else stopped the copy.
async fn backup_repo(
    state: &AppState,
    record: &RepositoryRecord,
    dest: &Path,
    report: &impl Fn(BackupStep, Option<RepoId>, u64, u64),
) -> Result<(RepoManifest, RepoHeads), Failure> {
    let backend = if let Some(handle) = state.repos.get(record.id) {
        Some(handle.backend_kind())
    } else {
        let jj = record.jj_repo_path.clone();
        tokio::task::spawn_blocking(move || crate::repo::read_store_type(&jj)).await?
    };
    let sources = {
        let (root, jj) = (record.root.clone(), record.jj_repo_path.clone());
        tokio::task::spawn_blocking(move || Sources::open(&root, &jj, backend)).await??
    };
    let copied = copy_repo(state, record, sources.git.as_ref(), dest, report).await;
    sources.check()?;
    copied
}

/// [`backup_repo`]'s copy: of the git directory `git`, or without one of the Reef cache.
#[allow(
    clippy::too_many_lines,
    reason = "steps 3 and 4 for one repository, git and Reef backends in order"
)]
async fn copy_repo(
    state: &AppState,
    record: &RepositoryRecord,
    git: Option<&GitDir>,
    dest: &Path,
    report: &impl Fn(BackupStep, Option<RepoId>, u64, u64),
) -> Result<(RepoManifest, RepoHeads), Failure> {
    let id = record.id;
    let root = dest.to_owned();
    let dir = repo_dir(dest, id);
    let jj = record.jj_repo_path.clone();
    let to = dir.join("repo");

    // 3. The stored artifacts, before the jj state (R3.02).
    let (artifact_files, artifact_bytes) = {
        let from = state.artifacts.dir(id).join("sha256");
        let into = dir.join(crate::artifacts::ARTIFACTS_DIR).join("sha256");
        let root = root.clone();
        tokio::task::spawn_blocking(move || copy_from(&root, &from, &into, &[], Existing::Keep))
            .await??
    };
    report(
        BackupStep::Artifacts,
        Some(id),
        artifact_files,
        artifact_bytes,
    );

    // The immutable operation files first, without the pause, so the
    // pause copies only those written since.
    let (mut files, mut bytes) = {
        let (root, jj, to) = (root.clone(), jj.clone(), to.clone());
        tokio::task::spawn_blocking(move || copy_immutable(&root, &jj, &to, Existing::Replace))
            .await??
    };
    // A Reef-backend repository's cache is flushed under the pause that
    // reads the op heads (ADR 0128 decision 11), so the index copied below
    // covers every object the operations reach.
    let reef_cache = if let Some(handle) = state.repos.get(id) {
        handle
            .call(|head| head.repo.reef_cache())
            .await
            .map_err(thread_failure)?
    } else {
        None
    };
    let pause = if let Some(handle) = state.repos.get(id) {
        let max = state.config.file.backup.quiesce_max;
        Some(handle.pause(max).await.map_err(thread_failure)?)
    } else {
        tracing::warn!(repo = %id, "repository is not open; copying its jj state without the pause");
        None
    };
    let paused = Instant::now();
    let copied = {
        let (root, jj, to) = (root.clone(), jj.clone(), to.clone());
        let cache = reef_cache.clone();
        tokio::task::spawn_blocking(move || {
            if let Some(cache) = cache {
                cache.flush().map_err(|error| {
                    let store = jj.join("store/reef");
                    if error.is_busy() {
                        cache_failure(id, &store, &to, true, error)
                    } else {
                        unreadable(&store, error)
                    }
                })?;
            }
            copy_operations(&root, &jj, &to)
        })
        .await?
    };
    let pause_ms = elapsed_ms(paused);
    drop(pause);
    let (heads, paused_files, paused_bytes) = copied?;
    drop(reef_cache);
    tracing::info!(
        repo = %id,
        pause_ms,
        paused_files,
        files = files + paused_files,
        "operations copied; the pause copied what was written meanwhile"
    );
    files += paused_files;
    bytes += paused_bytes;
    report(BackupStep::Operations, Some(id), files, bytes);

    // 4.
    if let Some(git) = git {
        // A tree that is not there copies as nothing, which `check_copy` finds.
        if let Some(into) = git.copy_in(&dir) {
            let (root, from) = (root.clone(), git.path.clone());
            let (git_files, git_bytes) =
                tokio::task::spawn_blocking(move || copy_git(&root, &from, &into)).await??;
            files += git_files;
            bytes += git_bytes;
            report(BackupStep::Objects, Some(id), git_files, git_bytes);
        }
    } else {
        let (root, from, dest_reef) = (root.clone(), jj.clone(), to.join("store/reef"));
        let copied = tokio::task::spawn_blocking(move || {
            // The live cache's index connection was flushed above and is now
            // dropped. Open a second cache instance and connection for the
            // copy, so reads and writes on the live instance never wait for
            // SQLite's backup API to copy the index (ADR 0128 decision 11).
            // Recovery skips the packs the live instance still locks.
            let store_dir = from.join("store");
            let backend = reef_lib::jj::ReefBackend::load(&store_dir, None)
                .map_err(|error| unreadable(&store_dir, error))?;
            make_dirs(Some(&root), &dest_reef).map_err(io_at(&dest_reef))?;
            let copied = backend.cache().backup_to(&dest_reef).map_err(|error| {
                cache_failure(id, &store_dir, &dest_reef, error.is_busy(), error)
            })?;
            let index = fs::metadata(dest_reef.join("index.sqlite3")).map_err(io_at(&dest_reef))?;
            Ok::<_, Failure>((copied.packs + 1, copied.bytes + index.len()))
        })
        .await??;
        files += copied.0;
        bytes += copied.1;
        report(BackupStep::Objects, Some(id), copied.0, copied.1);
    }
    let left_out = {
        let (dir, jj, git, op_heads) = (
            dir.clone(),
            jj.clone(),
            git.cloned(),
            heads.op_heads.clone(),
        );
        tokio::task::spawn_blocking(move || check_copy(&dir, &jj, git.as_ref(), &op_heads))
            .await??
    };
    for path in &left_out {
        tracing::warn!(repo = %id, path = %path.display(), "not in the backup");
    }
    let entry = RepoManifest {
        id: id.as_hex(),
        root: record.root.clone(),
        jj_repo_path: jj,
        colocated: git.is_some_and(|git| git.place == GitPlace::Colocated),
        op_heads: heads.op_heads.clone(),
        files,
        bytes,
        pause_ms,
        artifact_files,
        artifact_bytes,
        left_out,
        git_in: None,
    };
    Ok((entry, heads))
}

/// Checks that `dir`, the copy of the repository whose `.jj/repo` is `jj`, holds what a
/// restore of it opens: an operation head, each head's operation and view, every `type`
/// file, for a git store what [`check_git_copy`] does, and no link [`check_links`]
/// refuses. Reads only. A failure names the repository's own file. Returns the git data the
/// restore reads where it is.
fn check_copy(
    dir: &Path,
    jj: &Path,
    git: Option<&GitDir>,
    op_heads: &[String],
) -> Result<Vec<PathBuf>, Failure> {
    let copy = dir.join("repo");
    let failed = |file: &str, error| reading_copy(&copy.join(file), &jj.join(file), error);
    let heads: Vec<OperationIdHex> = op_heads
        .iter()
        .filter_map(|head| head.parse().ok())
        .collect();
    if heads.is_empty() {
        return Err(Failure::Repository(format!(
            "{}: no operation head",
            jj.join("op_heads").display()
        )));
    }
    reef_lib::stored::check_store_types(&copy).map_err(|(file, error)| failed(file, error))?;
    let store = op_store_dir(&copy).map_err(|error| failed("op_store/type", error))?;
    let written = |file: &str| match fs::metadata(copy.join(file)) {
        Ok(found) if found.is_file() && found.len() > 0 => Ok(()),
        Ok(_) => Err(Failure::Repository(format!(
            "{}: empty, or not a file",
            jj.join(file).display()
        ))),
        Err(error) => Err(failed(file, error)),
    };
    for head in heads
        .iter()
        .filter(|head| !reef_lib::stored::is_root_operation(head))
    {
        let operation = format!("{store}/operations/{}", head.as_str());
        written(&operation)?;
        let view = pollster::block_on(reef_lib::stored::view_of(&copy.join(store), head))
            .map_err(|error| reading_copy(&copy.join(&operation), &jj.join(&operation), error))?;
        written(&format!("{store}/views/{view}"))?;
    }
    let mut left_out = match git {
        Some(git) => check_git_copy(dir, jj, git)?,
        None => Vec::new(),
    };
    left_out.extend(check_links(dir, jj, git)?);
    Ok(left_out)
}

/// The git side of [`check_copy`]: the copy's `git_target` is the one `git` was found by,
/// and its `objects` is there. Returns what is not copied: a git
/// directory elsewhere, and the object directories borrowed from.
fn check_git_copy(dir: &Path, jj: &Path, git: &GitDir) -> Result<Vec<PathBuf>, Failure> {
    let target_copy = dir.join("repo/store/git_target");
    let target_live = jj.join("store/git_target");
    let target =
        fs::read(&target_copy).map_err(|error| reading_copy(&target_copy, &target_live, error))?;
    if target != git.target {
        return Err(Failure::Repository(format!(
            "{}: changed while it was backed up",
            target_live.display()
        )));
    }
    let live = git.path.join("objects");
    let not_a_directory = || Failure::Repository(format!("{}: not a directory", live.display()));
    let Some(copy) = git.copy_in(dir) else {
        // Read where it is, so a failure to is the repository's.
        let found = fs::metadata(&live).map_err(|error| unreadable(&live, error))?;
        if !found.is_dir() {
            return Err(not_a_directory());
        }
        let mut outside = vec![git.path.clone()];
        outside.extend(borrowed(&live, &live, &git.path)?);
        return Ok(outside);
    };
    let objects = copy.join("objects");
    match fs::metadata(&objects) {
        Ok(found) if found.is_dir() => {}
        Ok(_) => return Err(not_a_directory()),
        Err(error) => return Err(reading_copy(&objects, &live, error)),
    }
    borrowed(&objects, &live, &git.path)
}

/// Fails if `dir`, the copy of the repository whose `.jj/repo` is `jj`, has a link a
/// restore would refuse: one out of the copy where the repository's data belongs. The
/// backup holds it as a link, not as what it names. Returns what a git directory's
/// `config`, `modules` and `lfs` link to outside the copy.
fn check_links(dir: &Path, jj: &Path, git: Option<&GitDir>) -> Result<Vec<PathBuf>, Failure> {
    use super::restore::{holds_data, in_git, is_symbolic_ref};
    let within = fs::canonicalize(dir).map_err(|error| Failure::Backup(io_at(dir)(error)))?;
    let mut named = BTreeSet::new();
    for entry in walkdir::WalkDir::new(dir).min_depth(1).sort_by_file_name() {
        let entry = entry.map_err(|error| Failure::Backup(io_at(dir)(error.into())))?;
        if !entry.path_is_symlink() {
            continue;
        }
        let link = entry.path();
        let to = fs::read_link(link).map_err(|error| Failure::Backup(io_at(link)(error)))?;
        let relative = link.strip_prefix(dir).unwrap_or(link);
        // As the restore reads it: a symbolic ref, or a link that is not data.
        if let Some((_, path)) = in_git(relative)
            && (is_symbolic_ref(path, &to) || !holds_data(path))
        {
            let data_elsewhere = ["config", "modules", "lfs"]
                .iter()
                .any(|name| path.starts_with(name));
            let outside = !fs::canonicalize(link).is_ok_and(|at| at.starts_with(&within));
            if data_elsewhere
                && outside
                && let Some(git) = git
            {
                let live = git.path.join(path);
                let target = live.parent().unwrap_or(&live).join(&to);
                named.insert(fs::canonicalize(&live).unwrap_or(target));
            }
            continue;
        }
        match fs::canonicalize(link) {
            Ok(at) if at.starts_with(&within) => {}
            Err(error) if !is_of_content(&error) => {
                return Err(Failure::Backup(io_at(link)(error)));
            }
            _ => {
                let live = match (relative.strip_prefix("repo"), relative.strip_prefix("git")) {
                    (Ok(rest), _) => jj.join(rest),
                    (_, Ok(rest)) => git.map_or_else(|| rest.to_owned(), |git| git.path.join(rest)),
                    _ => relative.to_owned(),
                };
                return Err(Failure::Repository(format!(
                    "{}: a link to data the backup does not have",
                    live.display()
                )));
            }
        }
    }
    Ok(named.into_iter().collect())
}

/// The object directories that `objects` borrows from, in its `info/alternates` and theirs
/// in turn, which are not under the git directory `git`. `objects` is the directory a
/// restore reads, the copy's or the live one, and `live` the one it was copied from, which
/// its relative lines start at.
fn borrowed(objects: &Path, live: &Path, git: &Path) -> Result<Vec<PathBuf>, Failure> {
    let within = fs::canonicalize(git).map_err(|error| unreadable(git, error))?;
    let first = objects.join("info/alternates");
    let mut list = match fs::read(&first) {
        Ok(list) => list,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) if objects == live => return Err(unreadable(&first, error)),
        Err(error) => return Err(reading_copy(&first, &live.join("info/alternates"), error)),
    };
    let mut base = live.to_owned();
    let mut outside: Vec<PathBuf> = Vec::new();
    for read in 0.. {
        // As git reads it: a directory a line, `#` for a comment.
        for line in list.split(|byte| *byte == b'\n') {
            if line.is_empty() || line.starts_with(b"#") {
                continue;
            }
            let entry = line
                .strip_prefix(b"\"")
                .and_then(|line| line.strip_suffix(b"\""))
                .unwrap_or(line);
            let named = base.join(OsStr::from_bytes(entry));
            let path = fs::canonicalize(&named).unwrap_or(named);
            if !path.starts_with(&within) && !outside.contains(&path) {
                outside.push(path);
            }
        }
        let Some(next) = outside.get(read) else { break };
        base.clone_from(next);
        let file = base.join("info/alternates");
        list = match fs::read(&file) {
            Ok(list) => list,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(unreadable(&file, error)),
        };
    }
    Ok(outside)
}

/// Whether `error` says what is on disk, not that the disk cannot be read.
fn is_of_content(error: &io::Error) -> bool {
    use io::ErrorKind::{InvalidData, IsADirectory, NotADirectory, NotFound, UnexpectedEof};
    matches!(
        error.kind(),
        NotFound | NotADirectory | IsADirectory | InvalidData | UnexpectedEof
    ) || error.raw_os_error() == Some(libc::ELOOP)
}

/// What `error`, met reading `copy`, the copy of the repository's `live`, means: the
/// repository's failure if the copy does not hold it, or holds something else; the backup's
/// if the copy cannot be read.
fn reading_copy(copy: &Path, live: &Path, error: impl Error + Send + Sync + 'static) -> Failure {
    let mut current: Option<&(dyn Error + 'static)> = Some(&error);
    let mut found = None;
    while let Some(cause) = current {
        if let Some(io) = cause.downcast_ref::<io::Error>() {
            found = Some(io);
            break;
        }
        current = cause.source();
    }
    match found {
        Some(io) if !is_of_content(io) => {
            let kind = io.kind();
            Failure::Backup(io_at(copy)(io::Error::new(kind, error)))
        }
        Some(io)
            if matches!(
                io.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Failure::Repository(format!("{}: missing from the copy", live.display()))
        }
        _ => Failure::Repository(format!("{}: {}", live.display(), ErrorChain(&error))),
    }
}

/// The immutable files of `.jj/repo` at `jj` into `to`: operations, views,
/// and the git backend's extra-metadata tables (not their `heads/`). With
/// [`Existing::Keep`], only files not copied yet. Returns files and bytes.
/// Every repository has `op_store/`; a Reef one has no `store/extra/`.
fn copy_immutable(
    dest: &Path,
    jj: &Path,
    to: &Path,
    existing: Existing,
) -> Result<(u64, u64), Failure> {
    let mut files = 0;
    let mut bytes = 0;
    for (from, skip) in [("op_store", &[][..]), ("store/extra", &["heads"][..])] {
        let src = jj.join(from);
        if from == "op_store"
            && let Err(error) = fs::metadata(&src)
        {
            return Err(unreadable(&src, error));
        }
        let (f, b) = copy_from(dest, &src, &to.join(from), skip, existing)?;
        files += f;
        bytes += b;
    }
    Ok((files, bytes))
}

/// Step 3's copy under the pause, from `.jj/repo` at `jj` into `to`: heads
/// read first, then the files they reach: the immutable ones written since
/// [`copy_immutable`] ran, and the small mutable ones. Returns the heads,
/// files, and bytes.
fn copy_operations(dest: &Path, jj: &Path, to: &Path) -> Result<(RepoHeads, u64, u64), Failure> {
    let names = |dir: &Path| -> Result<Vec<String>, Failure> {
        let mut names = BTreeSet::new();
        for entry in fs::read_dir(dir).map_err(|error| unreadable(dir, error))? {
            let entry = entry.map_err(|error| unreadable(dir, error))?;
            if let Some(name) = entry.file_name().to_str()
                && !is_lock(name)
                && !name.starts_with('.')
            {
                names.insert(name.to_owned());
            }
        }
        Ok(names.into_iter().collect())
    };
    let heads_dir =
        op_heads_dir(jj).map_err(|error| unreadable(&jj.join("op_heads/type"), error))?;
    let op_heads = names(&jj.join(heads_dir))?;
    let extra = jj.join("store/extra");
    let extra_heads = if extra.join("heads").is_dir() {
        Some(names(&extra.join("heads"))?)
    } else {
        None
    };
    let mut files = 0;
    let mut bytes = 0;
    let mut add = |(f, b): (u64, u64)| {
        files += f;
        bytes += b;
    };
    let copy = |from: &str, skip: &[&str]| -> Result<(u64, u64), Failure> {
        copy_from(
            dest,
            &jj.join(from),
            &to.join(from),
            skip,
            Existing::Replace,
        )
    };
    add(copy_immutable(dest, jj, to, Existing::Keep)?);
    add(copy("workspace_store", &[])?);
    add(copy("submodule_store", &[])?);
    for file in [
        "type",
        "store/type",
        "store/git_target",
        "store/reef/format",
        "store/reef/remote.toml",
        "index/type",
        "op_heads/type",
    ] {
        add(copy(file, &[])?);
    }
    let index = index_dir(jj).map_err(|error| unreadable(&jj.join("index/type"), error))?;
    for dir in INDEX_DIRS {
        let path = to.join(index).join(dir);
        make_dirs(Some(dest), &path).map_err(io_at(&path))?;
    }
    Ok((
        RepoHeads {
            dir: heads_dir,
            op_heads,
            extra_heads,
        },
        files,
        bytes,
    ))
}

/// Step 4: a git repository at `from` into `into`, everything but the
/// objects first (refs before the objects they name), then the objects.
/// Leaves out [`GIT_SKIP`] at the top level and `*.lock` everywhere.
fn copy_git(dest: &Path, from: &Path, into: &Path) -> Result<(u64, u64), Failure> {
    let mut skip = GIT_SKIP.to_vec();
    skip.push("objects");
    let (files, bytes) = copy_from(dest, from, into, &skip, Existing::Replace)?;
    let (object_files, object_bytes) = copy_from(
        dest,
        &from.join("objects"),
        &into.join("objects"),
        &[],
        Existing::Replace,
    )?;
    Ok((files + object_files, bytes + object_bytes))
}

/// Copies the file or tree `src` to `dst`, creating parents, and returns
/// the files and bytes copied. Entries of `src` (when a directory) named in
/// `skip` are left out at the top level only; `*.lock` and `.tmp*` files
/// everywhere below `src`.
/// File mtimes are preserved (`utimensat` by path, which works on git's
/// read-only objects). A `src` that is a symlink is copied as what it leads
/// to; symlinks below it are copied as symlinks. Sockets, FIFOs and devices
/// are left out. A file that exists at `dst` is replaced; a directory there,
/// or a symlink that would then lead to itself, is an error.
///
/// Nothing is removed, created, or written outside `dst` with its own
/// symlinks resolved, and `src` and `dst` may not be the same directory or
/// one inside the other: either is an error (#761).
pub fn copy_tree(src: &Path, dst: &Path, skip: &[&str]) -> io::Result<(u64, u64)> {
    copy_tree_with(src, dst, skip, Existing::Replace)
}

/// What [`copy_tree_with`] does with a file that exists at the destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Existing {
    /// Replace it.
    Replace,
    /// Keep it: content-addressed files are the same.
    Keep,
    /// For the files of a live git `objects` directory. A file of the source that is damaged
    /// is not copied, whether or not the destination has one of its name. A loose object, and
    /// a pack with its index, is replaced when it has not the source's bytes and the source's
    /// hold what the name says: a power cut or a bad block can leave either copy wrong, at any
    /// length. Any other file may rightly differ (alternates, an index of the packs), so it is
    /// replaced only when it is how the source's begins, as a copy cut off leaves it.
    Repair,
    /// [`Existing::Repair`] for an `objects` directory being created, where there is no other
    /// copy: a damaged pack or pack index is copied all the same, since git reads what is
    /// whole in it.
    Create,
}

/// [`copy_tree`] with a choice for files that exist at the destination.
pub fn copy_tree_with(
    src: &Path,
    dst: &Path,
    skip: &[&str],
    existing: Existing,
) -> io::Result<(u64, u64)> {
    walk_copy(src, dst, skip, &[], existing, true).map(|copied| (copied.files, copied.bytes))
}

/// What a tree copy did.
#[derive(Debug, Default)]
pub(crate) struct Copied {
    /// The files and bytes copied.
    pub files: u64,
    pub bytes: u64,
    /// The damaged files [`Existing::Repair`] and [`Existing::Create`] found, by their path
    /// below the source.
    pub bad: Vec<(PathBuf, Bad)>,
}

/// What was done with a damaged file of the source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Bad {
    /// Not copied: the destination keeps its own file of that name.
    Kept,
    /// Not copied, and the destination has no file of that name.
    Absent,
    /// Copied, since it is the only copy.
    Restored,
}

/// [`copy_tree_with`], also leaving out the paths below `src` in `kept`.
/// Without `write` it changes nothing, and fails where writing would be
/// refused.
pub(crate) fn walk_copy(
    src: &Path,
    dst: &Path,
    skip: &[&str],
    kept: &[&Path],
    existing: Existing,
    write: bool,
) -> io::Result<Copied> {
    tree_copy(None, src, dst, skip, kept, existing, write).map_err(|error| match error {
        CopyError::Source(_, error) | CopyError::Dest(error) => error,
    })
}

/// [`copy_tree_with`] from a repository into the backup at `backup`.
fn copy_from(
    backup: &Path,
    src: &Path,
    dst: &Path,
    skip: &[&str],
    existing: Existing,
) -> Result<(u64, u64), Failure> {
    tree_copy(Some(backup), src, dst, skip, &[], existing, true)
        .map(|copied| (copied.files, copied.bytes))
        .map_err(|error| match error {
            CopyError::Source(path, error) => unreadable(&path, error),
            CopyError::Dest(source) => Failure::Backup(BackupError::Io {
                path: dst.to_owned(),
                source,
            }),
        })
}

/// Which side of a tree copy failed, and the source path when it was that one.
enum CopyError {
    Source(PathBuf, io::Error),
    Dest(io::Error),
}

/// Whether `error`, from copying `path`, says it was removed meanwhile. A
/// destination that went away gives the same error, so the source is looked
/// at again.
fn source_vanished(path: &Path, error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
        && matches!(
            fs::symlink_metadata(path),
            Err(again) if again.kind() == io::ErrorKind::NotFound
        )
}

/// [`fs::create_dir_all`] that makes nothing at or above `below`: a backup's
/// destination that went away is not made again on whatever is there now.
fn make_dirs(below: Option<&Path>, dir: &Path) -> io::Result<()> {
    let Some(root) = below else {
        return fs::create_dir_all(dir);
    };
    if dir == root {
        return fs::metadata(dir).map(drop);
    }
    match fs::create_dir(dir) {
        Err(_) if dir.is_dir() => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => match dir.parent() {
            Some(parent) if parent != root && parent.starts_with(root) => {
                make_dirs(below, parent)?;
                fs::create_dir(dir)
            }
            _ => Err(error),
        },
        result => result,
    }
}

/// Whether `path`, a file of `metadata`, is what made copying it fail: it is
/// not a regular file, or it cannot be read to its end.
fn at_fault(path: &Path, metadata: &Metadata) -> bool {
    !metadata.is_file()
        || fs::File::open(path)
            .and_then(|mut file| io::copy(&mut file, &mut io::sink()))
            .is_err()
}

/// What the path of a file below a git `objects` directory says of its bytes.
#[derive(Clone, Copy)]
pub(crate) enum Named {
    /// A loose object, named by the hash of what it inflates to.
    Loose(gix::ObjectId),
    /// A pack, named by the hash it ends with.
    Pack(gix::ObjectId),
    /// A pack's index or reverse index, named for its pack, whose hash is before its own.
    PackIndex(gix::ObjectId),
    /// An index of the packs or of the commits: it ends with the hash of the rest, and its
    /// name fixes nothing.
    Listing,
}

impl Named {
    /// Whether the name fixes the bytes, so that two files of it cannot rightly differ.
    fn fixes_bytes(self) -> bool {
        !matches!(self, Self::Listing)
    }
}

/// What the path `path`, below `objects`, says, if it says anything.
pub(crate) fn named_by_content(path: &Path) -> Option<Named> {
    let mut names = path.iter().map(|name| name.to_str().unwrap_or_default());
    let id = |hex: &str| gix::ObjectId::from_hex(hex.as_bytes()).ok();
    match (names.next(), names.next(), names.next(), names.next()) {
        (Some("pack"), Some("multi-pack-index"), None, _)
        | (Some("info"), Some("commit-graph"), None, _) => Some(Named::Listing),
        (Some("info"), Some("commit-graphs"), Some(name), None) => {
            (Path::new(name).extension()? == "graph").then_some(Named::Listing)
        }
        (Some("pack"), Some(name), None, _) => {
            let (hex, extension) = name.strip_prefix("pack-")?.split_once('.')?;
            match extension {
                "pack" => Some(Named::Pack(id(hex)?)),
                "idx" | "rev" => Some(Named::PackIndex(id(hex)?)),
                _ => None,
            }
        }
        (Some(directory), Some(name), None, _) if directory.len() == 2 => {
            id(&format!("{directory}{name}")).map(Named::Loose)
        }
        _ => None,
    }
}

/// Whether the file at `path` is whole: a loose object holds what its name says, any other
/// ends with the hash of the rest. One that cannot be read is not.
pub(crate) fn intact(path: &Path, named: Named) -> bool {
    let check = || -> io::Result<bool> {
        let mut file = io::BufReader::with_capacity(64 * 1024, fs::File::open(path)?);
        let kind = match named {
            Named::Loose(id) => {
                let mut hasher = gix::hash::hasher(id.kind());
                let mut inflate = gix::zlib::Decompress::new();
                let mut out = vec![0; 64 * 1024];
                loop {
                    let (read, written) = (inflate.total_in(), inflate.total_out());
                    let status = inflate
                        .decompress(file.fill_buf()?, &mut out, gix::zlib::FlushDecompress::None)
                        .map_err(io::Error::other)?;
                    let read =
                        usize::try_from(inflate.total_in() - read).map_err(io::Error::other)?;
                    let written =
                        usize::try_from(inflate.total_out() - written).map_err(io::Error::other)?;
                    hasher.update(&out[..written]);
                    file.consume(read);
                    if status == gix::zlib::Status::StreamEnd {
                        let found = hasher.try_finalize().map_err(io::Error::other)?;
                        return Ok(file.fill_buf()?.is_empty() && found == id);
                    }
                    // Cut off: nothing left to read, and the stream has not ended.
                    if read == 0 && written == 0 {
                        return Ok(false);
                    }
                }
            }
            Named::Pack(id) | Named::PackIndex(id) => id.kind(),
            // The byte after the signature and the version says which hash the file uses.
            Named::Listing => {
                let mut header = [0; 6];
                file.read_exact(&mut header)?;
                file.seek(io::SeekFrom::Start(0))?;
                match header[5] {
                    1 => gix::hash::Kind::Sha1,
                    2 => gix::hash::Kind::Sha256,
                    _ => return Ok(false),
                }
            }
        };
        let length = file.get_ref().metadata()?.len();
        let Some(mut rest) = length.checked_sub(kind.len_in_bytes() as u64) else {
            return Ok(false);
        };
        let mut hasher = gix::hash::hasher(kind);
        while rest > 0 {
            let buffer = file.fill_buf()?;
            if buffer.is_empty() {
                return Ok(false);
            }
            let take = usize::try_from(rest).map_or(buffer.len(), |rest| rest.min(buffer.len()));
            hasher.update(&buffer[..take]);
            file.consume(take);
            rest -= take as u64;
        }
        let mut trailer = vec![0; kind.len_in_bytes()];
        file.read_exact(&mut trailer)?;
        let found = hasher.try_finalize().map_err(io::Error::other)?;
        Ok(found.as_bytes() == trailer)
    };
    check().unwrap_or(false)
}

/// Whether the pack or index at `path` is the one of its name: it holds the pack's hash, at
/// its end or just before. True of any other file.
fn holds_name(path: &Path, named: Named) -> bool {
    let (id, hashes) = match named {
        Named::Pack(id) => (id, 1),
        Named::PackIndex(id) => (id, 2),
        Named::Loose(_) | Named::Listing => return true,
    };
    let read = || -> io::Result<bool> {
        let mut file = fs::File::open(path)?;
        let back = i64::try_from(hashes * id.as_slice().len()).map_err(io::Error::other)?;
        file.seek(io::SeekFrom::End(-back))?;
        let mut found = vec![0; id.as_slice().len()];
        file.read_exact(&mut found)?;
        Ok(found == id.as_slice())
    };
    read().unwrap_or(false)
}

/// Whether `live`, the file a restore found where it has `from`, is to stay
/// ([`Existing::Repair`]). `named` says that its name fixes its bytes. One that cannot be
/// read is not how `from` begins.
fn stays(from: &Path, live: &Path, named: bool) -> bool {
    let compare = || -> io::Result<bool> {
        let (mut from, mut live) = (fs::File::open(from)?, fs::File::open(live)?);
        let (whole, part) = (from.metadata()?.len(), live.metadata()?.len());
        // Only a file of the source's length, or a shorter one, can matter.
        if part > whole || (named && part != whole) {
            return Ok(!named);
        }
        let (mut left, mut right) = (vec![0; 64 * 1024], vec![0; 64 * 1024]);
        loop {
            let read = live.read(&mut left)?;
            if read == 0 {
                break;
            }
            from.read_exact(&mut right[..read])?;
            if left[..read] != right[..read] {
                return Ok(!named);
            }
        }
        Ok(named || part == whole)
    };
    compare().unwrap_or(false)
}

/// Where a restore writes `to` before renaming it, which a killed one leaves behind: at
/// the top of `into`, the directory copied into, where git reads no file it does not know,
/// since `git fsck` reads every file among `refs`. Beside `to` only where that is on another
/// filesystem, which a rename does not cross. A backup skips `*.lock`.
pub(crate) fn temporary_for(into: &Path, to: &Path) -> io::Result<PathBuf> {
    let parent = to.parent().unwrap_or(into);
    let device = |path: &Path| fs::metadata(path).map(|found| found.dev());
    let top = if device(parent)? == device(into)? {
        into
    } else {
        parent
    };
    Ok(top.join(format!("tmp_obj_reef_{}.lock", std::process::id())))
}

/// Removes `path` if it is there.
fn remove_if_there(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// [`walk_copy`], saying which side failed.
///
/// With `below`, the backup being written, no directory is made at or above it, and `src`
/// is a live repository: its writers may remove files meanwhile. Without it, `src` is a
/// backup, which nothing may remove files from, and each file of `dst` is written under a
/// temporary name and renamed, so that a name there always has a whole file (ADR 0020).
///
/// Either way `src` is held open, and the copy fails unless its path still names it at the
/// end: a drive that went away looks like files removed one by one.
#[allow(clippy::too_many_lines, reason = "one walk, entry by entry")]
fn tree_copy(
    below: Option<&Path>,
    src: &Path,
    dst: &Path,
    skip: &[&str],
    kept: &[&Path],
    existing: Existing,
    write: bool,
) -> Result<Copied, CopyError> {
    use CopyError::{Dest, Source};
    let live = below.is_some();
    // Walked as given, a linked `src` would be recreated as a link at `dst`,
    // and what is below it written back into `src` (#761).
    let src = match fs::canonicalize(src) {
        Ok(src) => src,
        // A live repository need not have it. A link that leads nowhere is not absent.
        Err(error)
            if live
                && error.kind() == io::ErrorKind::NotFound
                && fs::symlink_metadata(src).is_err() =>
        {
            return Ok(Copied::default());
        }
        Err(error) => return Err(Source(src.to_owned(), error)),
    };
    let held = Held::open(&src).map_err(|error| Source(src.clone(), error))?;
    // Resolved as `dst` is, which `make_dirs` compares it with.
    let below = below.map(fs::canonicalize).transpose().map_err(Dest)?;
    let below = below.as_deref();
    // A single file's own link is not followed: it is replaced.
    let dst = match (dst.parent(), dst.file_name()) {
        (Some(parent), Some(name)) if !src.is_dir() => real_path(parent).map_err(Dest)?.join(name),
        _ => real_path(dst).map_err(Dest)?,
    };
    if is_within(&dst, &src).map_err(|error| Source(src.clone(), error))?
        || is_within(&src, &dst).map_err(Dest)?
    {
        return Err(Dest(refused(format!(
            "cannot copy {} to {}: one is inside the other, or they are the same",
            src.display(),
            dst.display()
        ))));
    }
    let top = match dst.parent() {
        Some(parent) if !src.is_dir() => parent,
        _ => &dst,
    };
    let walk_failed = |error: walkdir::Error| {
        let path = error.path().unwrap_or(&src).to_owned();
        Source(path, io::Error::from(error))
    };
    let mut copied = Copied::default();
    let walk = walkdir::WalkDir::new(&src)
        .follow_links(false)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            let top_level_skip = entry.depth() == 1 && skip.iter().any(|skip| name == *skip);
            let is_kept = entry
                .path()
                .strip_prefix(&src)
                .is_ok_and(|relative| kept.contains(&relative));
            entry.depth() == 0
                || !(top_level_skip || is_kept || is_lock(&name) || is_temporary(&name))
        });
    for entry in walk {
        // A file renamed or removed since the directory was listed (a
        // writer's temporary file) was never part of what is copied.
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if live && vanished(error.io_error()) => continue,
            Err(error) => return Err(walk_failed(error)),
        };
        // `src` itself is `dst`: joining the empty path would add a slash.
        let to = match entry.path().strip_prefix(&src) {
            Ok(relative) if !relative.as_os_str().is_empty() => dst.join(relative),
            _ => dst.clone(),
        };
        let file_type = entry.file_type();
        if file_type.is_dir() {
            if to.is_dir() {
                continue;
            }
            if entry.depth() > 0 {
                check_inside(&dst, &to).map_err(Dest)?;
            }
            if write {
                make_dirs(below, &to).map_err(Dest)?;
            } else if fs::symlink_metadata(&to).is_ok() {
                return Err(Dest(refused(format!(
                    "{} is not a directory",
                    to.display()
                ))));
            }
            continue;
        }
        // Sockets, FIFOs and devices hold no repository data (git's fsmonitor
        // keeps a socket in `.git`), and reading one fails or never ends.
        if !(file_type.is_file() || file_type.is_symlink()) {
            continue;
        }
        let found = fs::symlink_metadata(&to).ok();
        let exists = found.is_some();
        if exists {
            let keep = match existing {
                Existing::Replace => false,
                Existing::Keep => true,
                Existing::Repair | Existing::Create => !write,
            };
            if keep {
                continue;
            }
        }
        if write && matches!(existing, Existing::Repair | Existing::Create) {
            let below_src = entry.path().strip_prefix(&src).unwrap_or(entry.path());
            let named = named_by_content(below_src);
            let damaged = named.is_some_and(|named| {
                // A whole file under another's name is damaged too. git once named packs
                // otherwise, so only where the live pack or index does hold its name.
                let live = if exists {
                    to.clone()
                } else {
                    to.with_extension("pack")
                };
                !intact(entry.path(), named)
                    || (!holds_name(entry.path(), named) && holds_name(&live, named))
            });
            if damaged {
                let only_copy = existing == Existing::Create
                    && matches!(named, Some(Named::Pack(_) | Named::PackIndex(_)))
                    && below_src.extension().is_some_and(|it| it != "rev");
                let bad = match (exists, only_copy) {
                    (true, _) => Bad::Kept,
                    (false, true) => Bad::Restored,
                    (false, false) => Bad::Absent,
                };
                copied.bad.push((below_src.to_owned(), bad));
                if bad != Bad::Restored {
                    continue;
                }
            } else if exists && stays(entry.path(), &to, named.is_some_and(Named::fixes_bytes)) {
                continue;
            }
        }
        if let Some(found) = found {
            check_replaceable(&entry, &to, &found).map_err(Dest)?;
        }
        if entry.depth() > 0 {
            check_inside(&dst, &to).map_err(Dest)?;
        }
        if !write {
            continue;
        }
        if let Some(parent) = to.parent() {
            make_dirs(below, parent).map_err(Dest)?;
        }
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(error) if live && vanished(error.io_error()) => continue,
            Err(error) => return Err(walk_failed(error)),
        };
        let source = |error| Source(entry.path().to_owned(), error);
        #[cfg(feature = "testing")]
        crate::testing::before_copy(entry.path());
        let at = if live {
            to.clone()
        } else {
            temporary_for(top, &to).map_err(Dest)?
        };
        // A read-only file (a git object) cannot be opened for writing: remove it, the
        // destination itself in a backup, a leftover of an earlier attempt in a restore.
        remove_if_there(&at).map_err(Dest)?;
        let written = (|| {
            let size = if file_type.is_symlink() {
                match fs::read_link(entry.path()) {
                    Ok(target) => std::os::unix::fs::symlink(target, &at).map_err(Dest)?,
                    Err(error) if live && error.kind() == io::ErrorKind::NotFound => {
                        return Ok(None);
                    }
                    Err(error) => return Err(source(error)),
                }
                None
            } else {
                match fs::copy(entry.path(), &at) {
                    Ok(size) => Some(size),
                    Err(error) if live && source_vanished(entry.path(), &error) => {
                        return Ok(None);
                    }
                    Err(error) if at_fault(entry.path(), &metadata) => return Err(source(error)),
                    Err(error) => return Err(Dest(error)),
                }
            };
            restore_mtime(&at, &metadata).map_err(Dest)?;
            if !live {
                fs::rename(&at, &to).map_err(Dest)?;
            }
            Ok(size)
        })();
        match written {
            Ok(Some(size)) => {
                copied.files += 1;
                copied.bytes += size;
            }
            Ok(None) => {}
            Err(error) => {
                if !live {
                    let _ = fs::remove_file(&at);
                }
                return Err(error);
            }
        }
    }
    // What went away looks, file by file, like files removed meanwhile.
    if !held.is_in_place() {
        let gone = io::Error::new(
            io::ErrorKind::NotFound,
            "moved, replaced or removed while it was copied",
        );
        return Err(Source(src.clone(), gone));
    }
    Ok(copied)
}

/// `path` with its symlinks resolved. What does not exist yet is kept as
/// written: it will be made of new directories.
fn real_path(path: &Path) -> io::Result<PathBuf> {
    let path = std::path::absolute(path)?;
    let existing = path
        .ancestors()
        .find(|ancestor| fs::symlink_metadata(ancestor).is_ok())
        .unwrap_or(&path);
    let real = fs::canonicalize(existing).map_err(|error| {
        let message = format!("resolve {}: {error}", existing.display());
        io::Error::new(error.kind(), message)
    })?;
    Ok(match path.strip_prefix(existing) {
        Ok(rest) if !rest.as_os_str().is_empty() => real.join(rest),
        _ => real,
    })
}

/// Whether `inner` is the directory `outer` or is inside it, by the
/// directory's identity, so another spelling of its path does not hide it.
pub(crate) fn is_within(inner: &Path, outer: &Path) -> io::Result<bool> {
    let outer = match fs::metadata(outer) {
        Ok(outer) => outer,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    Ok(inner
        .ancestors()
        .filter_map(|ancestor| fs::metadata(ancestor).ok())
        .any(|found| (found.dev(), found.ino()) == (outer.dev(), outer.ino())))
}

/// Fails unless the file or link `entry` can replace `found` at `to`: not a
/// directory, and not what a link would then lead to, which would leave
/// only the link.
fn check_replaceable(entry: &walkdir::DirEntry, to: &Path, found: &Metadata) -> io::Result<()> {
    if found.is_dir() {
        return Err(refused(format!(
            "{} is a directory, and the copy has a file or a link there",
            to.display()
        )));
    }
    if entry.file_type().is_symlink() {
        let target = to.parent().unwrap_or(to).join(fs::read_link(entry.path())?);
        if fs::metadata(target).is_ok_and(|at| (at.dev(), at.ino()) == (found.dev(), found.ino())) {
            return Err(refused(format!(
                "{} is what the link replacing it leads to",
                to.display()
            )));
        }
    }
    Ok(())
}

/// Fails unless the directory `to` goes in is really inside `root`, so
/// that no symlink on the way leads a write or a removal out of it.
fn check_inside(root: &Path, to: &Path) -> io::Result<()> {
    let parent = real_path(to.parent().unwrap_or(root))?;
    if parent.starts_with(root) {
        return Ok(());
    }
    Err(refused(format!(
        "refusing to write {}: a link puts it in {}, outside {}",
        to.display(),
        parent.display(),
        root.display()
    )))
}

fn refused(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

/// Whether a walk error is a file or directory that went away meanwhile.
fn vanished(error: Option<&io::Error>) -> bool {
    error.is_some_and(|error| error.kind() == io::ErrorKind::NotFound)
}

/// Whether `name` is a writer's temporary file: jj writes operations,
/// views, and tables through `.tmp*` files it renames into place.
fn is_temporary(name: &str) -> bool {
    name.starts_with(".tmp")
}

/// Whether `name` is a lock file (`*.lock`), which a copy leaves out.
fn is_lock(name: &str) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|extension| extension == "lock")
}

/// Whether an I/O or SQLite error is anywhere in `error`'s chain.
fn io_or_sqlite(error: &(dyn Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(error) = current {
        if error.is::<io::Error>() || error.is::<rusqlite::Error>() {
            return true;
        }
        current = error.source();
    }
    false
}

/// The op heads of `.jj/repo` at `jj`, sorted.
pub fn read_op_heads(jj: &Path) -> io::Result<Vec<OperationIdHex>> {
    let mut heads = Vec::new();
    for entry in fs::read_dir(jj.join(op_heads_dir(jj)?))? {
        let entry = entry?;
        if let Some(head) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<OperationIdHex>().ok())
        {
            heads.push(head);
        }
    }
    heads.sort();
    Ok(heads)
}

/// Logged when a backup fails, so the reason is in the daemon log too.
pub fn log_failure(error: &BackupError) {
    tracing::error!(error = %ErrorChain(error), "backup failed");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_disk_is_the_backups_failure_wherever_it_shows() {
        let at = Path::new("/repo");
        for error in [
            io::Error::from(io::ErrorKind::StorageFull),
            io::Error::from_raw_os_error(libc::EMFILE),
            io::Error::other(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL),
                None,
            )),
        ] {
            assert!(
                matches!(unreadable(at, error), Failure::Backup(_)),
                "not one repository's"
            );
        }
        for kind in [io::ErrorKind::NotFound, io::ErrorKind::PermissionDenied] {
            assert!(matches!(
                unreadable(at, io::Error::from(kind)),
                Failure::Repository(_)
            ));
        }
    }

    /// A copy says which side failed: the source a repository is read from,
    /// or the destination it is written to.
    #[test]
    fn a_failed_copy_is_blamed_on_its_side() {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |path: &Path, mode| {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        };
        let tmp = tempfile::tempdir().unwrap();
        // A copy names what it read by its real path.
        let real = fs::canonicalize(tmp.path()).unwrap();
        let (src, dst) = (real.join("src"), real.join("dst"));
        fs::create_dir(&src).unwrap();
        fs::write(src.join("file"), "content").unwrap();
        let copy = || tree_copy(None, &src, &dst, &[], &[], Existing::Replace, true);
        fs::write(&dst, "a file where the copy's directory goes").unwrap();
        assert!(matches!(copy(), Err(CopyError::Dest(_))));
        fs::remove_file(&dst).unwrap();

        // The file's own copy fails, on the destination's side and then on the source's.
        // Root passes both permission checks.
        fs::create_dir(&dst).unwrap();
        mode(&dst, 0o500);
        if fs::File::create(dst.join("probe")).is_err() {
            assert!(matches!(copy(), Err(CopyError::Dest(_))));
            assert!(matches!(
                copy_from(&real, &src, &dst, &[], Existing::Replace),
                Err(Failure::Backup(_))
            ));
        }
        mode(&dst, 0o700);
        mode(&src.join("file"), 0o000);
        if fs::File::open(src.join("file")).is_err() {
            assert!(matches!(
                copy(),
                Err(CopyError::Source(path, _)) if path == src.join("file")
            ));
        }
    }

    #[test]
    fn sockets_and_fifos_are_not_copied() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, dst) = (tmp.path().join("src"), tmp.path().join("dst"));
        fs::create_dir(&src).unwrap();
        fs::write(src.join("file"), "content").unwrap();
        let _listener = std::os::unix::net::UnixListener::bind(src.join("socket")).unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(src.join("fifo"))
            .status()
            .unwrap();
        assert!(made.success());

        assert_eq!(copy_tree(&src, &dst, &[]).unwrap(), (1, 7));
        assert!(!dst.join("socket").exists());
        assert!(!dst.join("fifo").exists());
    }

    /// What `fs::copy` calls a missing file may be the destination's.
    #[test]
    fn only_a_source_that_is_gone_vanished() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("file");
        let not_found = io::Error::from(io::ErrorKind::NotFound);
        assert!(source_vanished(&file, &not_found));
        fs::write(&file, "content").unwrap();
        assert!(!source_vanished(&file, &not_found));
    }

    #[test]
    fn a_destination_that_went_away_is_not_made_again() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("backup");
        let deep = dest.join("repos/id/repo");
        for gone in [&deep, &dest] {
            let error = make_dirs(Some(&dest), gone).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
            assert!(!dest.exists());
        }
        fs::create_dir(&dest).unwrap();
        make_dirs(Some(&dest), &deep).unwrap();
        make_dirs(Some(&dest), &deep).unwrap();
        assert!(deep.is_dir());
    }

    #[test]
    fn a_moved_or_replaced_destination_is_noticed() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("backup");
        fs::create_dir(&dest).unwrap();
        fs::write(dest.join(SQLITE_FILE), "db").unwrap();
        let destination = Destination::open(&dest).unwrap();
        destination.check().unwrap();
        let lost = || matches!(destination.check(), Err(BackupError::DestinationLost(_)));

        fs::remove_file(dest.join(SQLITE_FILE)).unwrap();
        assert!(lost(), "no database");
        fs::rename(&dest, tmp.path().join("moved")).unwrap();
        assert!(lost(), "moved");
        fs::create_dir(&dest).unwrap();
        fs::write(dest.join(SQLITE_FILE), "db").unwrap();
        assert!(lost(), "another directory at its path");
    }

    /// A drive that records what it is asked, and whether the manifest on
    /// disk said `complete` by then.
    #[derive(Default)]
    struct Recorder {
        manifest: PathBuf,
        calls: std::cell::RefCell<Vec<(&'static str, PathBuf, bool)>>,
        fail: Option<(PathBuf, io::ErrorKind)>,
        /// Run by the first flush.
        on_flush: std::cell::Cell<Option<Box<dyn FnOnce()>>>,
    }

    impl Recorder {
        fn record(&self, what: &'static str, path: &Path) -> Result<(), BackupError> {
            let complete = fs::read_to_string(&self.manifest)
                .is_ok_and(|text| text.contains("\"complete\": true"));
            self.calls
                .borrow_mut()
                .push((what, path.to_owned(), complete));
            match &self.fail {
                Some((at, kind)) if at == path => Err(io_at(path)(io::Error::from(*kind))),
                _ => Ok(()),
            }
        }
    }

    impl Disk for Recorder {
        fn fsync(&self, path: &Path) -> Result<(), BackupError> {
            self.record("fsync", path)
        }

        fn flush(&self, path: &Path) -> Result<(), BackupError> {
            if let Some(change) = self.on_flush.take() {
                change();
            }
            self.record("flush", path)
        }
    }

    /// A backup directory as `seal` finds it: a file, the database, and the manifest, not yet
    /// `complete`.
    fn ready_to_seal(dest: &Path) -> Manifest {
        fs::create_dir_all(dest.join("repos")).unwrap();
        fs::write(dest.join("repos/file"), "content").unwrap();
        fs::write(dest.join(SQLITE_FILE), "db").unwrap();
        let manifest = Manifest {
            version: MANIFEST_VERSION,
            created_at: String::new(),
            daemon_instance_id: String::new(),
            reef_version: String::new(),
            jj_lib_version: String::new(),
            state_dir: PathBuf::new(),
            repos: Vec::new(),
            missing: Vec::new(),
            sqlite: SqliteManifest { pages: 1, bytes: 2 },
            complete: false,
        };
        write_manifest(&manifest, dest).unwrap();
        manifest
    }

    #[test]
    fn complete_is_written_after_the_syncs_and_then_synced() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = fs::canonicalize(tmp.path()).unwrap().join("backup");
        let manifest = ready_to_seal(&dest);
        let disk = Recorder {
            manifest: dest.join(MANIFEST_FILE),
            ..Recorder::default()
        };

        seal(&disk, manifest, &Destination::open(&dest).unwrap()).unwrap();

        let calls = disk.calls.into_inner();
        let flushed = calls.iter().position(|call| call.0 == "flush").unwrap();
        let (before, after) = calls.split_at(flushed + 1);
        let synced: BTreeSet<&Path> = before[..flushed]
            .iter()
            .map(|call| call.1.as_path())
            .collect();
        let everything: Vec<PathBuf> = walkdir::WalkDir::new(&dest)
            .into_iter()
            .map(|entry| entry.unwrap().into_path())
            .collect();
        assert_eq!(synced, everything.iter().map(PathBuf::as_path).collect());
        assert!(before.iter().all(|call| !call.2), "{before:?}");
        assert_eq!(
            after,
            [
                ("fsync", dest.join(MANIFEST_FILE), true),
                ("fsync", dest.clone(), true),
                ("flush", dest.clone(), true),
            ]
        );
    }

    /// Moves `dest` away and makes another directory at its path, with a database.
    fn replace(dest: &Path) {
        fs::rename(dest, dest.with_extension("moved")).unwrap();
        ready_to_seal(dest);
    }

    /// `seal` neither syncs nor marks a directory that is not the one the backup began in,
    /// whether it was replaced before the sync or during it.
    #[test]
    fn a_replaced_destination_is_not_sealed() {
        for during in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let dest = fs::canonicalize(tmp.path()).unwrap().join("backup");
            let manifest = ready_to_seal(&dest);
            let destination = Destination::open(&dest).unwrap();
            let disk = Recorder {
                manifest: dest.join(MANIFEST_FILE),
                ..Recorder::default()
            };
            if during {
                let dest = dest.clone();
                disk.on_flush.set(Some(Box::new(move || replace(&dest))));
            } else {
                replace(&dest);
            }

            let sealed = seal(&disk, manifest, &destination);

            assert!(
                matches!(sealed, Err(BackupError::DestinationLost(_))),
                "{during}: {sealed:?}"
            );
            assert_eq!(disk.calls.into_inner().is_empty(), !during);
            let written = fs::read_to_string(dest.join(MANIFEST_FILE)).unwrap();
            assert!(!written.contains("\"complete\": true"), "{written}");
        }
    }

    #[test]
    fn nothing_is_removed_from_a_replaced_destination() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("backup");
        ready_to_seal(&dest);
        let destination = Destination::open(&dest).unwrap();
        replace(&dest);
        let record = RepositoryRecord {
            id: RepoId::generate(),
            root: PathBuf::from("/repo"),
            jj_repo_path: PathBuf::from("/repo/.jj/repo"),
            colocated: false,
            registered_at: Timestamp::now(),
            tracked_files: None,
        };
        let theirs = repo_dir(&dest, record.id);
        fs::create_dir_all(&theirs).unwrap();

        let left = leave_out(&destination, &record, "damaged".to_owned());

        assert!(
            matches!(left, Err(BackupError::DestinationLost(_))),
            "{left:?}"
        );
        assert!(theirs.is_dir());
    }

    #[test]
    fn new_parents_are_synced_and_an_unreadable_one_is_passed_over() {
        let dest = Path::new("/a/b/c/d");
        let existing = Some(Path::new("/a/b"));
        let synced = |fail| {
            let disk = Recorder {
                fail,
                ..Recorder::default()
            };
            let result = sync_new_parents(&disk, dest, existing);
            let paths: Vec<PathBuf> = disk.calls.into_inner().into_iter().map(|c| c.1).collect();
            (result.is_ok(), paths)
        };
        let both = vec![PathBuf::from("/a/b/c"), PathBuf::from("/a/b")];
        assert_eq!(synced(None), (true, both.clone()));
        let denied = Some(("/a/b/c".into(), io::ErrorKind::PermissionDenied));
        assert_eq!(synced(denied), (true, both));
        let broken = Some(("/a/b/c".into(), io::ErrorKind::Other));
        assert_eq!(synced(broken), (false, vec![PathBuf::from("/a/b/c")]));
    }

    #[test]
    fn a_closing_thread_stops_the_backup_and_a_panicked_one_does_not() {
        let id = RepoId::generate();
        assert!(matches!(
            thread_failure(RepoThreadError::Closed { id }),
            Failure::Backup(_)
        ));
        assert!(matches!(
            thread_failure(RepoThreadError::Panicked { id }),
            Failure::Repository(_)
        ));
    }

    #[test]
    fn a_busy_or_unwritable_cache_copy_stops_the_backup() {
        use reef_pack::CacheError;
        let id = RepoId::generate();
        let failed = |error: CacheError| {
            let at = Path::new("/cache");
            cache_failure(id, at, at, error.is_busy(), error)
        };
        let Failure::Backup(busy) = failed(CacheError::Busy("retired".to_owned())) else {
            panic!("a busy cache is not a damaged repository");
        };
        assert!(busy.to_string().contains("run the backup again"), "{busy}");
        assert!(matches!(
            failed(CacheError::Io(io::Error::from(io::ErrorKind::Other))),
            Failure::Backup(BackupError::Io { .. })
        ));
        assert!(matches!(
            failed(CacheError::Corrupt("short pack".to_owned())),
            Failure::Repository(_)
        ));
    }

    #[test]
    fn a_repository_without_its_operation_store_is_not_copied() {
        let tmp = tempfile::tempdir().unwrap();
        let failed = copy_immutable(
            tmp.path(),
            tmp.path(),
            &tmp.path().join("copy"),
            Existing::Replace,
        );
        assert!(matches!(
            failed,
            Err(Failure::Repository(why)) if why.contains("op_store")
        ));
    }

    /// The walk over what a backup can hold.
    #[test]
    fn syncing_takes_read_only_files_and_dangling_links() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("backup");
        fs::create_dir_all(dest.join("objects/ab")).unwrap();
        let object = dest.join("objects/ab/cd");
        fs::write(&object, "object").unwrap();
        fs::set_permissions(&object, fs::Permissions::from_mode(0o444)).unwrap();
        std::os::unix::fs::symlink("nowhere", dest.join("objects/link")).unwrap();
        sync_tree(&Drive, &dest).unwrap();

        fs::set_permissions(&object, fs::Permissions::from_mode(0o000)).unwrap();
        // Root opens it anyway.
        if fs::File::open(&object).is_err() {
            let error = sync_tree(&Drive, &dest).unwrap_err();
            assert!(
                matches!(&error, BackupError::Io { path, .. } if path.ends_with("ab/cd")),
                "{error:?}"
            );
        }
    }

    /// Finding 1: a restore writes beside the file and renames, so a copy that fails leaves
    /// what was there.
    #[test]
    fn a_file_that_cannot_be_copied_leaves_the_old_one_whole() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempfile::tempdir().unwrap();
        let (src, dst) = (tmp.path().join("src"), tmp.path().join("dst"));
        fs::create_dir(&src).unwrap();
        fs::create_dir(&dst).unwrap();
        fs::write(src.join("ref"), "new\n").unwrap();
        fs::write(dst.join("ref"), "old\n").unwrap();
        fs::set_permissions(src.join("ref"), fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads it all the same.
        if fs::File::open(src.join("ref")).is_ok() {
            return;
        }
        copy_tree(&src, &dst, &[]).unwrap_err();
        assert_eq!(fs::read_to_string(dst.join("ref")).unwrap(), "old\n");
        assert_eq!(fs::read_dir(&dst).unwrap().count(), 1);
    }

    /// What a killed restore leaves of a file it was writing is nothing to git.
    #[test]
    fn git_passes_over_what_a_killed_restore_leaves() {
        let tmp = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(tmp.path())
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&output.stderr).into_owned();
            assert!(output.status.success(), "git {args:?}: {said}");
            said + &String::from_utf8_lossy(&output.stdout)
        };
        git(&["init", "--quiet"]);
        let dot_git = tmp.path().join(".git");
        // A restore copies into `.git`, and apart into its `objects`.
        for (into, written) in [
            (dot_git.clone(), "refs/heads/name"),
            (dot_git.join("objects"), "ab/cdef"),
            (dot_git.join("objects"), "pack/pack-1.pack"),
        ] {
            let to = into.join(written);
            fs::create_dir_all(to.parent().unwrap()).unwrap();
            // Cut off, as a copy the kill interrupted is.
            let left = temporary_for(&into, &to).unwrap();
            fs::write(&left, "cut").unwrap();
            let said = git(&["fsck", "--full", "--strict"]);
            assert!(!said.contains("tmp_obj_reef"), "{written}: {said}");
            fs::remove_file(left).unwrap();
        }
        assert_eq!(git(&["for-each-ref"]), "");
    }

    #[test]
    fn copy_tree_skips_top_level_names_and_locks_and_keeps_mtimes() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir_all(src.join("objects/ab")).unwrap();
        fs::create_dir_all(src.join("logs")).unwrap();
        fs::write(src.join("objects/ab/cd"), "object").unwrap();
        fs::write(src.join("objects/ab/index"), "nested index stays").unwrap();
        fs::write(src.join("logs/HEAD"), "log").unwrap();
        fs::write(src.join("index"), "git index").unwrap();
        fs::write(src.join("HEAD.lock"), "lock").unwrap();
        fs::write(src.join("HEAD"), "ref").unwrap();
        std::os::unix::fs::symlink("HEAD", src.join("link")).unwrap();
        let single = tmp.path().join("single/type");
        assert_eq!(copy_tree(&src.join("HEAD"), &single, &[]).unwrap(), (1, 3));
        assert_eq!(fs::read_to_string(&single).unwrap(), "ref");
        let old = fs::File::open(src.join("objects/ab/cd")).unwrap();
        old.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_000_000))
            .unwrap();
        let mut perms = fs::metadata(src.join("objects/ab/cd"))
            .unwrap()
            .permissions();
        perms.set_readonly(true);
        fs::set_permissions(src.join("objects/ab/cd"), perms).unwrap();

        let dst = tmp.path().join("dst");
        let (files, bytes) = copy_tree(&src, &dst, &["index", "logs"]).unwrap();
        assert_eq!(files, 3, "cd, nested index, HEAD");
        assert_eq!(bytes, 6 + 18 + 3);
        assert!(!dst.join("index").exists());
        assert!(!dst.join("logs").exists());
        assert!(!dst.join("HEAD.lock").exists());
        assert!(dst.join("objects/ab/index").exists());
        assert_eq!(fs::read_link(dst.join("link")).unwrap(), Path::new("HEAD"));
        let mtime = fs::metadata(dst.join("objects/ab/cd"))
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(
            mtime,
            std::time::UNIX_EPOCH + Duration::from_secs(1_000_000)
        );

        // Again over the copy: read-only files are replaced, or kept.
        assert_eq!(copy_tree(&src, &dst, &["index", "logs"]).unwrap().0, 3);
        let kept = copy_tree_with(&src, &dst, &["index", "logs"], Existing::Keep).unwrap();
        assert_eq!(kept, (0, 0));
    }

    #[test]
    fn a_linked_root_is_copied_as_the_directory_it_leads_to() {
        let tmp = tempfile::tempdir().unwrap();
        // `.tmp*`: what the walk skips below the root, not the root itself.
        let real = tmp.path().join(".tmp-real");
        fs::create_dir(&real).unwrap();
        fs::write(real.join("a"), "data").unwrap();
        for (name, target) in [
            ("absolute", real.as_path()),
            ("relative", Path::new(".tmp-real")),
        ] {
            let link = tmp.path().join(name);
            std::os::unix::fs::symlink(target, &link).unwrap();
            let dst = tmp.path().join(format!("copy-of-{name}"));
            assert_eq!(copy_tree(&link, &dst, &[]).unwrap(), (1, 4));
            assert!(fs::symlink_metadata(&dst).unwrap().is_dir());
            assert_eq!(fs::read_to_string(dst.join("a")).unwrap(), "data");
            assert_eq!(fs::read_to_string(real.join("a")).unwrap(), "data");
        }
    }

    #[test]
    fn a_copy_never_writes_outside_its_destination() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, dst) = (tmp.path().join("src"), tmp.path().join("dst"));
        let outside = tmp.path().join("outside");
        fs::create_dir_all(src.join("sub/deeper")).unwrap();
        fs::write(src.join("sub/deeper/x"), "from src").unwrap();
        fs::write(src.join("sub/kept"), "from src").unwrap();
        fs::create_dir(&dst).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("kept"), "outside").unwrap();
        std::os::unix::fs::symlink(&outside, dst.join("sub")).unwrap();
        for existing in [Existing::Replace, Existing::Keep] {
            let error = copy_tree_with(&src, &dst, &[], existing).unwrap_err();
            assert!(error.to_string().contains("outside"), "{error}");
            assert_eq!(fs::read_to_string(outside.join("kept")).unwrap(), "outside");
            assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
        }

        // A link where a single file goes is replaced, not written through.
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(outside.join("kept"), &link).unwrap();
        copy_tree(&src.join("sub/kept"), &link, &[]).unwrap();
        assert_eq!(fs::read_to_string(outside.join("kept")).unwrap(), "outside");
        assert_eq!(fs::read_to_string(&link).unwrap(), "from src");
    }

    #[test]
    fn a_copy_never_replaces_a_file_by_a_link_to_it() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, dst) = (tmp.path().join("src"), tmp.path().join("dst"));
        fs::create_dir(&src).unwrap();
        fs::create_dir(&dst).unwrap();
        fs::write(dst.join("config"), "the only copy").unwrap();
        for target in [dst.join("config"), PathBuf::from("config")] {
            std::os::unix::fs::symlink(target, src.join("config")).unwrap();
            copy_tree(&src, &dst, &[]).unwrap_err();
            assert_eq!(
                fs::read_to_string(dst.join("config")).unwrap(),
                "the only copy"
            );
            fs::remove_file(src.join("config")).unwrap();
        }
    }

    #[test]
    fn a_copy_onto_or_into_itself_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, link) = (tmp.path().join("src"), tmp.path().join("link"));
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("a"), "a").unwrap();
        fs::write(src.join("sub/a"), "sub a").unwrap();
        std::os::unix::fs::symlink(&src, &link).unwrap();
        for (from, to) in [
            (src.clone(), src.clone()),
            (src.clone(), link.clone()),
            (link.clone(), src.clone()),
            (src.clone(), src.join("new/deeper")),
            (src.join("sub"), src.clone()),
            (src.join("a"), src.join("a")),
        ] {
            let error = copy_tree(&from, &to, &[]).unwrap_err();
            assert!(
                error.to_string().contains("inside"),
                "{from:?} {to:?}: {error}"
            );
            assert_eq!(fs::read_to_string(src.join("a")).unwrap(), "a");
            assert_eq!(fs::read_to_string(src.join("sub/a")).unwrap(), "sub a");
            assert_eq!(fs::read_dir(&src).unwrap().count(), 2);
        }
    }
}
