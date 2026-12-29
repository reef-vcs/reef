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
//! A repository that cannot be read is left out: its directory is removed,
//! the manifest names it in `missing`, and [`run`] fails with
//! [`BackupError::Partial`] after the rest is written. A failure of the
//! destination, the disk, or the database copy stops the whole backup.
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
//! 4. Without the pause: the git repository (`store/git`, or a colocated
//!    `.git`), refs first and objects after, so every copied ref names a
//!    copied object, mtimes preserved so R1.17's `git gc --prune` sees the
//!    same ages after a restore. Objects written meanwhile are harmless
//!    extras: jj writes objects before the operations naming them.
//! 5. The heads read at step 3 into `repo/` and `heads.json`. After every
//!    repository, every file and directory of the backup is synced, then
//!    the manifest again with `complete: true` and synced too (`seal`),
//!    and `meta.last_backup_at = now`, which R1.17's GC reads. A partial backup
//!    sets it too, since it only widens what GC keeps.

use std::collections::BTreeSet;
use std::error::Error;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::os::fd::AsRawFd as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use reef_api::v1::{BackupResponse, BackupStep};
use reef_lib::error::{Classify, ErrorChain, ErrorKind, classify_by_source};
use reef_lib::jj::{BackendKind, JJ_LIB_VERSION, OperationIdHex, op_heads_dir};
use reef_lib::telemetry::elapsed_ms;
use tokio::sync::mpsc;

use crate::backend::fs_util::restore_mtime;
use crate::daemon::{AppState, PrivateDirError};
use crate::db::{DbError, META_DAEMON_INSTANCE_ID, META_LAST_BACKUP_AT};
use crate::error::{Advice, Advise};
use crate::model::{RepoId, RepositoryRecord, Timestamp};
use crate::repo::RepoThreadError;

pub use reef_client::backup::{
    MANIFEST_FILE, MANIFEST_VERSION, Manifest, ManifestError, MissingRepo, RepoManifest,
    SqliteManifest,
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
    #[error("{}", partial_message(.dest, .missing))]
    Partial {
        /// The backup's directory, complete but for `missing`.
        dest: PathBuf,
        /// What it could not copy.
        missing: Vec<MissingRepo>,
    },
}

fn partial_message(dest: &Path, missing: &[MissingRepo]) -> String {
    let mut message = format!("{} is a partial backup; not copied:", dest.display());
    for repo in missing {
        // Writing to a `String` cannot fail.
        let _ = write!(
            message,
            " repository {} at {}: {};",
            repo.id,
            repo.root.display(),
            repo.error
        );
    }
    message.pop();
    message
}

impl Classify for BackupError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::NotAbsolute(_) | Self::DestInStateDir(_) => ErrorKind::InvalidArgument,
            Self::DestNotEmpty(_) => ErrorKind::AlreadyExists,
            Self::DestNotOwned { .. } => ErrorKind::PermissionDenied,
            Self::Busy(error) => error.kind(),
            Self::Io { source, .. } => classify_by_source(source),
            Self::Sqlite(_) | Self::Partial { .. } => ErrorKind::Io,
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

/// Marks the manifest complete and writes it once everything in `dest` is on
/// disk, returning once the manifest is too, so a power loss after a backup
/// reported success takes none of it.
async fn seal(mut manifest: Manifest, dest: &Path) -> Result<Manifest, BackupError> {
    let dest = dest.to_owned();
    tokio::task::spawn_blocking(move || {
        sync_tree(&dest)?;
        manifest.complete = true;
        write_manifest(&manifest, &dest)?;
        fsync(&dest.join(MANIFEST_FILE))?;
        fsync(&dest)?;
        flush_drive(&dest)?;
        Ok(manifest)
    })
    .await?
}

/// Syncs every file and directory under `dest`, and `dest`'s name in its
/// parent. Each gets a plain `fsync` and one [`flush_drive`] covers them all:
/// on macOS flushing the drive for each file takes milliseconds apiece.
fn sync_tree(dest: &Path) -> Result<(), BackupError> {
    let dest = fs::canonicalize(dest).map_err(io_at(dest))?;
    for entry in walkdir::WalkDir::new(&dest) {
        let entry = entry.map_err(|error| BackupError::Io {
            path: dest.clone(),
            source: error.into(),
        })?;
        // A symlink is only its name, which its directory's sync covers.
        if !entry.file_type().is_symlink() {
            fsync(entry.path())?;
        }
    }
    if let Some(parent) = dest.parent() {
        fsync(parent)?;
    }
    flush_drive(&dest)
}

/// `fsync(2)` on the file or directory at `path`. On macOS this hands it to
/// the drive without flushing the drive's cache, which
/// [`fs::File::sync_all`] also does there.
fn fsync(path: &Path) -> Result<(), BackupError> {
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

/// Flushes the drive's cache through the directory at `path`. A filesystem
/// that cannot, a network share for one, has only the `fsync`s already done.
fn flush_drive(path: &Path) -> Result<(), BackupError> {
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
            Err(Failure::Backup(error)) => return Err(error),
            Err(Failure::Repository(error)) => {
                tracing::error!(repo = %record.id, %error, "repository not backed up");
                let dir = repo_dir(dest, record.id);
                match crate::backend::fs_util::remove_all(&dir) {
                    Err(source) if source.kind() != io::ErrorKind::NotFound => {
                        return Err(BackupError::Io { path: dir, source });
                    }
                    _ => {}
                }
                manifest.missing.push(MissingRepo {
                    id: record.id.as_hex(),
                    root: record.root.clone(),
                    error,
                });
            }
        }
    }

    // 5.
    for (id, repo_heads) in heads {
        let dir = repo_dir(dest, id);
        tokio::task::spawn_blocking(move || repo_heads.write(&dir)).await??;
        report(BackupStep::Heads, Some(id), 0, 0);
    }
    let manifest = seal(manifest, dest).await?;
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
            for parent in dest.ancestors().skip(1) {
                fsync(parent)?;
                if Some(parent) == existing {
                    break;
                }
            }
            Ok(())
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
    fn write(&self, dir: &Path) -> Result<(), BackupError> {
        let repo = dir.join("repo");
        let write_names = |at: &Path, names: &[String]| -> Result<(), BackupError> {
            fs::create_dir_all(at).map_err(io_at(at))?;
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

/// Steps 3 and 4 for one repository.
#[allow(
    clippy::too_many_lines,
    reason = "steps 3 and 4 for one repository, git and Reef backends in order"
)]
async fn backup_repo(
    state: &AppState,
    record: &RepositoryRecord,
    dest: &Path,
    report: &impl Fn(BackupStep, Option<RepoId>, u64, u64),
) -> Result<(RepoManifest, RepoHeads), Failure> {
    let id = record.id;
    let dir = repo_dir(dest, id);
    let jj = record.jj_repo_path.clone();
    let to = dir.join("repo");

    // 3. The stored artifacts, before the jj state (R3.02).
    let (artifact_files, artifact_bytes) = {
        let from = state.artifacts.dir(id).join("sha256");
        let into = dir.join(crate::artifacts::ARTIFACTS_DIR).join("sha256");
        tokio::task::spawn_blocking(move || {
            if !from.is_dir() {
                return Ok((0, 0));
            }
            copy_from(&from, &into, &[], Existing::Keep)
        })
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
        let (jj, to) = (jj.clone(), to.clone());
        tokio::task::spawn_blocking(move || copy_immutable(&jj, &to, Existing::Replace)).await??
    };
    // A Reef-backend repository's cache is flushed under the pause that
    // reads the op heads (ADR 0128 decision 11), so the index copied below
    // covers every object the operations reach.
    let thread_failure = |error: RepoThreadError| match error {
        // The daemon is closing the repository, perhaps to stop.
        RepoThreadError::Closed { .. } => Failure::from(error),
        RepoThreadError::Panicked { .. } => Failure::Repository(error.to_string()),
    };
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
        let (jj, to) = (jj.clone(), to.clone());
        let cache = reef_cache.clone();
        tokio::task::spawn_blocking(move || {
            if let Some(cache) = cache {
                cache
                    .flush()
                    .map_err(|error| unreadable(&jj.join("store/reef"), error))?;
            }
            copy_operations(&jj, &to)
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
    let backend = if let Some(handle) = state.repos.get(id) {
        Some(handle.backend_kind())
    } else {
        let jj = jj.clone();
        tokio::task::spawn_blocking(move || crate::repo::read_store_type(&jj)).await?
    };
    // Without the store type, which objects to copy cannot be told.
    let Some(backend) = backend else {
        return Err(Failure::Repository(format!(
            "{}: missing, unreadable or not a store type Reef has",
            jj.join("store/type").display()
        )));
    };
    if backend == BackendKind::Reef {
        let (from, dest_reef) = (jj.clone(), to.join("store/reef"));
        let copied = tokio::task::spawn_blocking(move || {
            // The live cache's index connection was flushed above and is now
            // dropped. Open a second cache instance and connection for the
            // copy, so reads and writes on the live instance never wait for
            // SQLite's backup API to copy the index (ADR 0128 decision 11).
            // Recovery skips the packs the live instance still locks.
            let store_dir = from.join("store");
            let backend = reef_lib::jj::ReefBackend::load(&store_dir, None)
                .map_err(|error| unreadable(&store_dir, error))?;
            let copied = backend.cache().backup_to(&dest_reef).map_err(|error| {
                // An I/O or SQLite error does not say which side failed, so
                // only the cache's own findings are the repository's.
                if io_or_sqlite(&error) {
                    Failure::Backup(BackupError::Io {
                        path: dest_reef.clone(),
                        source: io::Error::other(error),
                    })
                } else {
                    unreadable(&store_dir, error)
                }
            })?;
            let index = fs::metadata(dest_reef.join("index.sqlite3")).map_err(io_at(&dest_reef))?;
            Ok::<_, Failure>((copied.packs + 1, copied.bytes + index.len()))
        })
        .await??;
        files += copied.0;
        bytes += copied.1;
        report(BackupStep::Objects, Some(id), copied.0, copied.1);
    } else {
        let git = if record.colocated {
            let from = record.root.join(".git");
            // A missing tree copies as nothing, which would list a repository
            // without its objects.
            fs::metadata(&from).map_err(|error| unreadable(&from, error))?;
            Some((from, dir.join("git")))
        } else {
            let internal = jj.join("store/git");
            // `git_target` names this directory when the objects are the
            // repository's own; elsewhere they are not part of the backup.
            if fs::read_to_string(jj.join("store/git_target"))
                .is_ok_and(|target| target.trim() == "git")
            {
                fs::metadata(&internal).map_err(|error| unreadable(&internal, error))?;
            }
            internal.is_dir().then(|| (internal, to.join("store/git")))
        };
        if let Some((from, into)) = git {
            let (git_files, git_bytes) =
                tokio::task::spawn_blocking(move || copy_git(&from, &into)).await??;
            files += git_files;
            bytes += git_bytes;
            report(BackupStep::Objects, Some(id), git_files, git_bytes);
        }
    }
    let entry = RepoManifest {
        id: id.as_hex(),
        root: record.root.clone(),
        jj_repo_path: jj,
        colocated: record.colocated,
        op_heads: heads.op_heads.clone(),
        files,
        bytes,
        pause_ms,
        artifact_files,
        artifact_bytes,
    };
    Ok((entry, heads))
}

/// The immutable files of `.jj/repo` at `jj` into `to`: operations, views,
/// and the git backend's extra-metadata tables (not their `heads/`). With
/// [`Existing::Keep`], only files not copied yet. Returns files and bytes.
/// Every repository has `op_store/`; a Reef one has no `store/extra/`.
fn copy_immutable(jj: &Path, to: &Path, existing: Existing) -> Result<(u64, u64), Failure> {
    let mut files = 0;
    let mut bytes = 0;
    for (from, skip) in [("op_store", &[][..]), ("store/extra", &["heads"][..])] {
        let src = jj.join(from);
        if let Err(error) = fs::metadata(&src) {
            if from != "op_store" && error.kind() == io::ErrorKind::NotFound {
                continue;
            }
            return Err(unreadable(&src, error));
        }
        let (f, b) = copy_from(&src, &to.join(from), skip, existing)?;
        files += f;
        bytes += b;
    }
    Ok((files, bytes))
}

/// Step 3's copy under the pause, from `.jj/repo` at `jj` into `to`: heads
/// read first, then the files they reach: the immutable ones written since
/// [`copy_immutable`] ran, and the small mutable ones. Returns the heads,
/// files, and bytes.
fn copy_operations(jj: &Path, to: &Path) -> Result<(RepoHeads, u64, u64), Failure> {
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
        let src = jj.join(from);
        if !src.exists() {
            return Ok((0, 0));
        }
        copy_from(&src, &to.join(from), skip, Existing::Replace)
    };
    add(copy_immutable(jj, to, Existing::Keep)?);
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
    for dir in INDEX_DIRS {
        let path = to.join("index").join(dir);
        fs::create_dir_all(&path).map_err(io_at(&path))?;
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
fn copy_git(from: &Path, into: &Path) -> Result<(u64, u64), Failure> {
    let mut skip = GIT_SKIP.to_vec();
    skip.push("objects");
    let (files, bytes) = copy_from(from, into, &skip, Existing::Replace)?;
    let objects = from.join("objects");
    let (object_files, object_bytes) = if objects.is_dir() {
        copy_from(&objects, &into.join("objects"), &[], Existing::Replace)?
    } else {
        (0, 0)
    };
    Ok((files + object_files, bytes + object_bytes))
}

/// Copies the file or tree `src` to `dst`, creating parents, and returns
/// the files and bytes copied. Entries of `src` (when a directory) named in
/// `skip` are left out at the top level only; `*.lock` and `.tmp*` files
/// everywhere.
/// File mtimes are preserved (`utimensat` by path, which works on git's
/// read-only objects), and symlinks are copied as symlinks. A file that
/// exists at `dst` is replaced.
pub fn copy_tree(src: &Path, dst: &Path, skip: &[&str]) -> io::Result<(u64, u64)> {
    copy_tree_with(src, dst, skip, Existing::Replace)
}

/// What [`copy_tree_with`] does with a file that exists at the destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Existing {
    /// Replace it.
    Replace,
    /// Keep it: content-addressed files (git objects) are the same.
    Keep,
}

/// [`copy_tree`] with a choice for files that exist at the destination.
pub fn copy_tree_with(
    src: &Path,
    dst: &Path,
    skip: &[&str],
    existing: Existing,
) -> io::Result<(u64, u64)> {
    walk_copy(src, dst, skip, existing).map_err(|error| match error {
        CopyError::Source(_, error) | CopyError::Dest(error) => error,
    })
}

/// [`copy_tree_with`] from a repository into the backup.
fn copy_from(
    src: &Path,
    dst: &Path,
    skip: &[&str],
    existing: Existing,
) -> Result<(u64, u64), Failure> {
    walk_copy(src, dst, skip, existing).map_err(|error| match error {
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

/// Whether `path`, a file of `metadata`, is what made copying it fail: it is
/// not a regular file, or it cannot be read to its end.
fn at_fault(path: &Path, metadata: &fs::Metadata) -> bool {
    !metadata.is_file()
        || fs::File::open(path)
            .and_then(|mut file| io::copy(&mut file, &mut io::sink()))
            .is_err()
}

fn walk_copy(
    src: &Path,
    dst: &Path,
    skip: &[&str],
    existing: Existing,
) -> Result<(u64, u64), CopyError> {
    use CopyError::{Dest, Source};
    let walk_failed = |error: walkdir::Error| {
        let path = error.path().unwrap_or(src).to_owned();
        Source(path, io::Error::from(error))
    };

    let mut files = 0;
    let mut bytes = 0;
    let walk = walkdir::WalkDir::new(src)
        .follow_links(false)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            let top_level_skip = entry.depth() == 1 && skip.iter().any(|skip| name == *skip);
            !top_level_skip && !is_lock(&name) && !is_temporary(&name)
        });
    for entry in walk {
        // A file renamed or removed since the directory was listed (a
        // writer's temporary file) was never part of what is copied.
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if vanished(error.io_error()) => continue,
            Err(error) => return Err(walk_failed(error)),
        };
        // `src` itself is `dst`: joining the empty path would add a slash.
        let to = match entry.path().strip_prefix(src) {
            Ok(relative) if !relative.as_os_str().is_empty() => dst.join(relative),
            _ => dst.to_owned(),
        };
        let file_type = entry.file_type();
        if file_type.is_dir() {
            fs::create_dir_all(&to).map_err(Dest)?;
            continue;
        }
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent).map_err(Dest)?;
        }
        let exists = fs::symlink_metadata(&to).is_ok();
        if exists && existing == Existing::Keep {
            continue;
        }
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(error) if vanished(error.io_error()) => continue,
            Err(error) => return Err(walk_failed(error)),
        };
        let source = |error| Source(entry.path().to_owned(), error);
        if exists {
            // A read-only file (a git object) cannot be opened for writing;
            // replace it instead.
            fs::remove_file(&to).map_err(Dest)?;
        }
        if file_type.is_symlink() {
            match fs::read_link(entry.path()) {
                Ok(target) => std::os::unix::fs::symlink(target, &to).map_err(Dest)?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(source(error)),
            }
        } else {
            match fs::copy(entry.path(), &to) {
                Ok(copied) => bytes += copied,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) if at_fault(entry.path(), &metadata) => return Err(source(error)),
                Err(error) => return Err(Dest(error)),
            }
            files += 1;
        }
        restore_mtime(&to, &metadata).map_err(Dest)?;
    }
    Ok((files, bytes))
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
        let tmp = tempfile::tempdir().unwrap();
        let (src, dst) = (tmp.path().join("src"), tmp.path().join("dst"));
        fs::create_dir_all(src.join("nested")).unwrap();
        fs::write(src.join("nested/file"), "content").unwrap();
        fs::write(&dst, "a file where the copy's directory goes").unwrap();
        assert!(matches!(
            walk_copy(&src, &dst, &[], Existing::Replace),
            Err(CopyError::Dest(_))
        ));

        fs::remove_file(&dst).unwrap();
        let socket = src.join("nested/socket");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        assert!(matches!(
            walk_copy(&src, &dst, &[], Existing::Replace),
            Err(CopyError::Source(path, _)) if path == socket
        ));
        fs::remove_file(&socket).unwrap();

        let unreadable = src.join("nested/file");
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads it anyway.
        if fs::File::open(&unreadable).is_err() {
            assert!(matches!(
                walk_copy(&src, &dst, &[], Existing::Replace),
                Err(CopyError::Source(path, _)) if path == unreadable
            ));
        }
    }

    #[test]
    fn a_repository_without_its_operation_store_is_not_copied() {
        let tmp = tempfile::tempdir().unwrap();
        let failed = copy_immutable(tmp.path(), &tmp.path().join("copy"), Existing::Replace);
        assert!(matches!(
            failed,
            Err(Failure::Repository(why)) if why.contains("op_store")
        ));
    }

    /// Only the walk is tested: what a sync does shows after a power loss.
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
        sync_tree(&dest).unwrap();

        fs::set_permissions(&object, fs::Permissions::from_mode(0o000)).unwrap();
        // Root opens it anyway.
        if fs::File::open(&object).is_err() {
            let error = sync_tree(&dest).unwrap_err();
            assert!(
                matches!(&error, BackupError::Io { path, .. } if path.ends_with("ab/cd")),
                "{error:?}"
            );
        }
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
}
