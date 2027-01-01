//! [`export_to_dir`]: a Reef-backend repository written out as a bare git repository, which
//! needs nothing of Reef to use.
//!
//! What makes a run safe to stop and to repeat is the order. The pack is written beside its
//! final name and synced, then named, then read back; the branches and tags change last, all
//! by one rename of `packed-refs`. `reef-export`, the marker that says this directory is an
//! export's to write, records what those refs are and, before they change, what they are
//! about to be, so the next run knows a ref somebody else moved from one this export did.
//!
//! Nothing here follows a link in the directory.

mod marker;
mod refs;
mod tags;
mod verify;

use std::collections::{BTreeMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use futures::TryStreamExt as _;
use gix::bstr::ByteSlice as _;
use gix::objs::Kind;
use jj_lib::backend::CommitId;
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use jj_lib::revset::ResolvedRevsetExpression;
use nix::libc;

use self::marker::{Marker, Pending, Record};
use self::tags::{Annotation, Other};
use super::pack::{PackSink, Packed};
use super::{ExportError, Exported, Exporter, GitObjectSink};
use crate::error::{Classify, ErrorKind, classify_by_source};
use crate::jj::git_check::gix_hash;
use crate::jj::migrate::free_bytes;

/// The marker's name in the directory.
const MARKER: &str = "reef-export";
const LOCK: &str = "reef-export.lock";
/// What a run writes in `objects/pack` before it is whole; git reads neither.
const TEMPORARY_PACK: &str = "tmp_reef_pack";
const TEMPORARY_INDEX: &str = "tmp_reef_idx";

/// What to export to a directory.
#[derive(Clone, Copy, Debug)]
pub struct ExportRequest<'a> {
    /// The branches, each by its git name without `refs/heads/` and the commit it is at. The
    /// first one becomes `HEAD` of a new export.
    pub branches: &'a [(String, CommitId)],
    /// The git repository the repository was migrated from, when it is still here: where
    /// annotated tags, tags of files and trees, and old trees Reef cannot rewrite come from.
    pub originals: Option<&'a Path>,
    /// The free space to leave on the volume, as a migration does. A run that finds less
    /// stops.
    pub min_free_bytes: u64,
}

/// What an export to a directory wrote, and what whoever asked for it has to be told.
#[derive(Debug)]
pub struct DirExport {
    /// What this run wrote of the history. [`Exported::heads`] are the branches' and tags'
    /// commits.
    pub history: Exported,
    /// How many annotated tags and objects of tags of files and trees this run wrote.
    pub tag_objects: u64,
    /// How many bytes this run's pack takes.
    pub pack_bytes: u64,
    /// The branches and tags this export holds, by full name, with what each points to.
    pub refs: Vec<(String, gix::ObjectId)>,
    /// Tags written as a plain pointer to their commit that may have been annotated: the
    /// message and signature, if there were any, are only in the git repository the
    /// repository was migrated from. Without [`ExportRequest::originals`] that is every
    /// plain tag, since nothing here says which were.
    pub plain_tags: Vec<String>,
    /// Tags that could not be written: a conflicted one, or one of a file or tree that
    /// [`ExportRequest::originals`] cannot give whole. Without the originals a tag of a
    /// file or tree is not known of at all.
    pub missing_tags: Vec<String>,
    /// Tags whose commit is not in the history of any branch asked for.
    pub left_out_tags: Vec<String>,
}

/// Why nothing, or not all of it, was exported to a directory. Its refs are as they were.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ExportDirError {
    /// A git-backed repository, which is ordinary git already.
    #[error("this repository keeps its history in git already: push it with git")]
    NotReef,
    /// No branch was asked for, or one is at no commit.
    #[error("there is no commit to export{}", .0.as_ref().map(|name| format!(" for {name}")).unwrap_or_default())]
    NoCommit(Option<String>),
    /// The directory is neither new, empty, nor an export's.
    #[error("{} cannot be exported to: {why}", dir.display())]
    Occupied {
        /// The directory asked for.
        dir: PathBuf,
        /// What it has instead.
        why: String,
    },
    /// Another export is writing to the directory.
    #[error("another export is writing to {}: try again when it finishes", .0.display())]
    Busy(PathBuf),
    /// git does not take the name.
    #[error("git cannot have a branch or tag named {0:?}")]
    RefName(String),
    /// git holds a ref as a file, so no ref can be a directory of another.
    #[error("git cannot have both {0} and {1}")]
    RefClash(String, String),
    /// A branch or tag in the directory is not as the last export left it.
    #[error(
        "{0} was changed in the export directory by something else: nothing was changed. Move \
         that ref away, or export to a new directory"
    )]
    Moved(String),
    /// The repository's ref is not ahead of what was exported: history was rewritten, or a
    /// tag moved.
    #[error(
        "{0} is no longer ahead of what was exported there: nothing was changed. Export to a \
         new directory"
    )]
    NotFastForward(String),
    /// [`ExportRequest::originals`] cannot be read as the repository's git history.
    #[error("{} cannot be read as the git repository this was migrated from: {why}", path.display())]
    Originals {
        /// The path given.
        path: PathBuf,
        /// Why not.
        why: String,
    },
    /// The volume has less than the free space to keep.
    #[error("{free} bytes are free, under the {floor} to keep: make room, then export again")]
    LowDiskSpace {
        /// The free space found.
        free: u64,
        /// The free space to keep.
        floor: u64,
    },
    /// What was written does not read back as itself.
    #[error("the exported repository does not read back: {0}")]
    ReadBack(String),
    /// The history cannot be written to git.
    #[error(transparent)]
    Export(#[from] ExportError),
    /// A file could not be read or written.
    #[error("{}", path.display())]
    Io {
        /// The path.
        path: PathBuf,
        /// The failure.
        source: io::Error,
    },
}

impl Classify for ExportDirError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::NotReef => ErrorKind::Unsupported,
            Self::NoCommit(_) | Self::RefName(_) | Self::RefClash(..) | Self::Originals { .. } => {
                ErrorKind::InvalidArgument
            }
            Self::Occupied { .. } | Self::Moved(_) | Self::NotFastForward(_) => ErrorKind::Conflict,
            Self::Busy(_) | Self::LowDiskSpace { .. } => ErrorKind::Unavailable,
            Self::ReadBack(_) => ErrorKind::Internal,
            Self::Export(error) => error.kind(),
            Self::Io { source, .. } => classify_by_source(source),
        }
    }
}

type Result<T, E = ExportDirError> = std::result::Result<T, E>;

fn io_at(path: &Path) -> impl FnOnce(io::Error) -> ExportDirError + use<'_> {
    move |source| ExportDirError::Io {
        path: path.to_owned(),
        source,
    }
}

/// A place a test can kill an export.
#[derive(Clone, Copy, Debug)]
enum Point {
    DirectoryMade,
    Writing,
    PackSynced,
    PackNamed,
    PackInstalled,
    ReadBack,
    RefsWritten,
}

/// With the `testing` feature, aborts the process at the point `REEF_EXPORT_ABORT` names.
fn hit(point: Point) {
    #[cfg(feature = "testing")]
    if std::env::var("REEF_EXPORT_ABORT").is_ok_and(|wanted| wanted == format!("{point:?}")) {
        std::process::abort();
    }
    let _ = point;
}

/// The directory of an export, locked for this run.
struct Directory {
    path: PathBuf,
    marker: Option<Marker>,
    _lock: File,
}

impl Directory {
    /// Takes `path`, which it makes with `create_dir` or finds empty or marked by an earlier
    /// export. It writes nothing into any other.
    fn open(path: &Path) -> Result<Self> {
        // Without a trailing `/` or `.`, which would follow a link.
        let path: PathBuf = path.components().collect();
        let occupied = |why: &str| ExportDirError::Occupied {
            dir: path.clone(),
            why: why.to_owned(),
        };
        if path.file_name().is_none() {
            return Err(occupied("name the directory itself, not one above it"));
        }
        match std::fs::symlink_metadata(&path) {
            Ok(found) if found.is_dir() => {}
            Ok(_) => return Err(occupied("it is a link or a file")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                std::fs::create_dir(&path).map_err(io_at(&path))?;
            }
            Err(error) => return Err(io_at(&path)(error)),
        }
        // What a run killed before its first marker leaves.
        let unmarked = |name: &str| name == LOCK || name == format!("{MARKER}.tmp");
        if Marker::read(&path)?.is_none() {
            for entry in std::fs::read_dir(&path).map_err(io_at(&path))? {
                let name = entry.map_err(io_at(&path))?.file_name();
                if !name.to_str().is_some_and(unmarked) {
                    return Err(occupied("it is not empty, and no export made it"));
                }
            }
        }
        let lock_path = path.join(LOCK);
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&lock_path)
            .map_err(io_at(&lock_path))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Err(ExportDirError::Busy(path)),
            Err(std::fs::TryLockError::Error(error)) => return Err(io_at(&lock_path)(error)),
        }
        // Read again under the lock, which another run may have held until now.
        let marker = Marker::read(&path)?;
        Ok(Self {
            path,
            marker,
            _lock: lock,
        })
    }

    fn occupied(&self, why: impl Into<String>) -> ExportDirError {
        ExportDirError::Occupied {
            dir: self.path.clone(),
            why: why.into(),
        }
    }

    /// Makes what is not there of a bare repository, and refuses what is there in another
    /// form.
    fn lay_out(&self, hash: gix::hash::Kind, head: &str) -> Result<()> {
        for name in [
            "objects",
            "objects/info",
            "objects/pack",
            "refs",
            "refs/heads",
            "refs/tags",
        ] {
            let path = self.path.join(name);
            match std::fs::symlink_metadata(&path) {
                Ok(found) if found.is_dir() => {}
                Ok(_) => return Err(self.occupied(format!("its {name} is not a directory"))),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    std::fs::create_dir(&path).map_err(io_at(&path))?;
                }
                Err(error) => return Err(io_at(&path)(error)),
            }
        }
        let config = match hash {
            gix::hash::Kind::Sha256 => {
                "[core]\n\trepositoryformatversion = 1\n\tfilemode = true\n\tbare = true\n\
                 [extensions]\n\tobjectformat = sha256\n"
            }
            _ => "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = true\n",
        };
        for (name, contents) in [
            ("config", config.to_owned()),
            ("HEAD", format!("ref: refs/heads/{head}\n")),
        ] {
            let path = self.path.join(name);
            match std::fs::symlink_metadata(&path) {
                Ok(found) if found.is_file() => {}
                Ok(_) => return Err(self.occupied(format!("its {name} is not a file"))),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    write_atomically(&path, contents.as_bytes())?;
                }
                Err(error) => return Err(io_at(&path)(error)),
            }
        }
        let borrowed = self.path.join("objects/info/alternates");
        if std::fs::symlink_metadata(&borrowed).is_ok() {
            return Err(self.occupied("it takes objects from another repository (alternates)"));
        }
        sync_directory(&self.path)
    }

    fn pack_directory(&self) -> PathBuf {
        self.path.join("objects/pack")
    }

    /// Finishes or undoes what a run that was stopped left: when any ref shows what it was
    /// about to write, its one rename of the refs happened, and otherwise no ref leads into
    /// its pack, which goes.
    fn recover(&self, marker: &mut Marker, current: &refs::Refs) -> Result<()> {
        let pack = self.pack_directory();
        for name in [TEMPORARY_PACK, TEMPORARY_INDEX] {
            remove(&pack.join(name))?;
        }
        let Some(pending) = marker.pending.take() else {
            return Ok(());
        };
        let happened = pending.refs.iter().any(|(name, new)| {
            marker.refs.get(name).is_none_or(|old| old.git != new.git) && current.is(name, new.git)
        });
        if happened {
            marker.refs.extend(pending.refs);
        } else if let Some(checksum) = pending.pack {
            for extension in ["idx", "pack"] {
                remove(&pack.join(format!("pack-{checksum}.{extension}")))?;
            }
        }
        marker.write(&self.path)
    }
}

fn remove(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(io_at(path)(error)),
        _ => Ok(()),
    }
}

fn sync_directory(path: &Path) -> Result<()> {
    File::open(path)
        .and_then(|directory| directory.sync_all())
        .map_err(io_at(path))
}

/// Replaces `path` with a file of `contents`, whole or not at all, and synced. A link at
/// `path` is replaced, not followed.
fn write_atomically(path: &Path, contents: &[u8]) -> Result<()> {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = PathBuf::from(temporary);
    remove(&temporary)?;
    let written = super::pack::create_new(&temporary).and_then(|mut file| {
        io::Write::write_all(&mut file, contents)?;
        file.sync_all()
    });
    written.map_err(io_at(&temporary))?;
    std::fs::rename(&temporary, path).map_err(io_at(path))?;
    sync_directory(path.parent().unwrap_or(path))
}

/// The pack being written, which keeps the disk's floor and leaves out what the directory
/// already has.
struct Floor<'a> {
    pack: PackSink,
    has: &'a gix::Repository,
    volume: &'a Path,
    min_free: u64,
    /// Bytes of the pack at the last look at the disk.
    looked: u64,
    objects: u64,
    low: Option<u64>,
}

impl Floor<'_> {
    fn check(&mut self) -> io::Result<()> {
        self.looked = self.pack.written();
        let free = free_bytes(self.volume)?;
        if free < self.min_free {
            self.low = Some(free);
            return Err(io::Error::from(io::ErrorKind::StorageFull));
        }
        Ok(())
    }
}

impl GitObjectSink for Floor<'_> {
    fn put(
        &mut self,
        kind: Kind,
        id: gix::ObjectId,
        size: u64,
        body: &mut dyn Read,
        base: Option<gix::ObjectId>,
    ) -> io::Result<()> {
        // Read as often as migration reads it: every 1,000 objects or 64 MiB.
        self.objects += 1;
        if self.objects.is_multiple_of(1000) || self.pack.written() - self.looked >= 64 << 20 {
            self.check()?;
        }
        self.pack.put(kind, id, size, body, base)?;
        if self.objects == 1 {
            hit(Point::Writing);
        }
        Ok(())
    }
}

/// A ref this run is to have, and the commit it stands for when it is one of Reef's.
struct Planned {
    commit: Option<CommitId>,
    /// `None` until the commit's git id is known.
    git: Option<gix::ObjectId>,
}

/// What `repo` has for the branches and tags of `request`.
struct Plan {
    refs: BTreeMap<String, Planned>,
    missing_tags: Vec<String>,
    left_out_tags: Vec<String>,
}

impl Plan {
    async fn make(repo: &ReadonlyRepo, request: &ExportRequest<'_>) -> Result<Self> {
        let root = repo.store().root_commit_id();
        let mut refs = BTreeMap::new();
        for (name, commit) in request.branches {
            if commit == root {
                return Err(ExportDirError::NoCommit(Some(name.clone())));
            }
            refs.insert(
                full_name("refs/heads/", name)?,
                Planned {
                    commit: Some(commit.clone()),
                    git: None,
                },
            );
        }
        if refs.is_empty() {
            return Err(ExportDirError::NoCommit(None));
        }
        let mut missing_tags = Vec::new();
        let mut tags = Vec::new();
        for (name, target) in repo.view().local_tags() {
            match target.as_normal() {
                Some(commit) => tags.push((name.as_str().to_owned(), commit.clone())),
                None => missing_tags.push(name.as_str().to_owned()),
            }
        }
        let heads = request.branches.iter().map(|(_, id)| id.clone()).collect();
        let targets = tags.iter().map(|(_, id)| id.clone()).collect();
        let reached = ResolvedRevsetExpression::commits(targets)
            .intersection(&ResolvedRevsetExpression::commits(heads).ancestors());
        let reached: HashSet<CommitId> = reached
            .evaluate(repo)
            .map_err(backend)?
            .stream()
            .try_collect()
            .await
            .map_err(backend)?;
        let mut left_out_tags = Vec::new();
        for (name, commit) in tags {
            if commit != *root && reached.contains(&commit) {
                refs.insert(
                    full_name("refs/tags/", &name)?,
                    Planned {
                        commit: Some(commit),
                        git: None,
                    },
                );
            } else {
                left_out_tags.push(name);
            }
        }
        Ok(Self {
            refs,
            missing_tags,
            left_out_tags,
        })
    }
}

fn backend(error: impl std::error::Error + Send + Sync + 'static) -> ExportDirError {
    ExportError::Backend(crate::jj::git_check::other(error)).into()
}

fn full_name(prefix: &str, name: &str) -> Result<String> {
    let full = format!("{prefix}{name}");
    if gix::validate::reference::name(full.as_bytes().as_bstr()).is_err() {
        return Err(ExportDirError::RefName(name.to_owned()));
    }
    Ok(full)
}

/// Opens a git repository without the settings of whoever runs this, nor its replace refs.
fn open_git(
    path: &Path,
) -> std::result::Result<gix::Repository, Box<dyn std::error::Error + Send + Sync>> {
    let options = gix::open::Options::isolated().config_overrides(["core.useReplaceRefs=false"]);
    Ok(gix::open_opts(path, options)?)
}

fn open_originals(path: &Path, hash: gix::hash::Kind) -> Result<gix::Repository> {
    let refused = |why: String| ExportDirError::Originals {
        path: path.to_owned(),
        why,
    };
    let repo = open_git(path).map_err(|error| refused(error.to_string()))?;
    if repo.object_hash() != hash {
        return Err(refused("its git ids are of the other hash".to_owned()));
    }
    Ok(repo)
}

/// A run's new pack, synced under its temporary names.
struct NewPack {
    /// Its checksum and objects; `None` when there was nothing to write.
    finished: Option<(String, Vec<Packed>)>,
    bytes: u64,
    history: Exported,
    plain_tags: Vec<String>,
    tag_objects: u64,
}

/// Writes what the directory does not have yet to a pack under temporary names, and
/// completes the plan's git ids. Nothing is left of a pack that fails.
async fn write_pack(
    exporter: &mut Exporter<'_>,
    plan: &mut Plan,
    have: &[CommitId],
    originals: Option<&gix::Repository>,
    others: &tags::Others,
    directory: &Directory,
    request: &ExportRequest<'_>,
) -> Result<NewPack> {
    let destination = open_git(&directory.path)
        .map_err(|error| directory.occupied(format!("git cannot open it: {error}")))?;
    if let Some(originals) = originals {
        exporter.add_originals(originals.clone());
    }
    // An earlier export may have put there what the originals no longer hold.
    exporter.add_originals(destination.clone());

    let pack = directory.pack_directory();
    let temporary = pack.join(TEMPORARY_PACK);
    let hash = gix_hash(exporter.hash);
    let mut sink = Floor {
        pack: PackSink::create(&temporary, hash).map_err(io_at(&temporary))?,
        has: &destination,
        volume: &directory.path,
        min_free: request.min_free_bytes,
        looked: 0,
        objects: 0,
        low: None,
    };
    let written = write_objects(exporter, plan, have, originals, others, &mut sink).await;
    let (history, plain_tags, tag_objects) = match written {
        Ok(written) => written,
        Err(error) => {
            let low = sink.low;
            drop(sink);
            remove(&temporary)?;
            return Err(match low {
                Some(free) => ExportDirError::LowDiskSpace {
                    free,
                    floor: request.min_free_bytes,
                },
                None => error,
            });
        }
    };
    let bytes = sink.pack.written();
    let index = pack.join(TEMPORARY_INDEX);
    let finished = sink.pack.finish(&index).map_err(io_at(&temporary))?;
    if finished.is_none() {
        remove(&temporary)?;
    }
    Ok(NewPack {
        finished,
        bytes,
        history,
        plain_tags,
        tag_objects,
    })
}

/// Gives a pack and its index the names git reads, the pack first: git looks for `.idx`
/// files, so it sees both or neither.
fn install(
    directory: &Path,
    finished: Option<(String, Vec<Packed>)>,
) -> Result<(Option<PathBuf>, Vec<Packed>)> {
    let Some((checksum, objects)) = finished else {
        return Ok((None, Vec::new()));
    };
    let pack = directory.join(format!("pack-{checksum}.pack"));
    std::fs::rename(directory.join(TEMPORARY_PACK), &pack).map_err(io_at(&pack))?;
    hit(Point::PackNamed);
    let index = directory.join(format!("pack-{checksum}.idx"));
    std::fs::rename(directory.join(TEMPORARY_INDEX), &index).map_err(io_at(&index))?;
    sync_directory(directory)?;
    Ok((Some(pack), objects))
}

/// Changes the refs, all at once, and records that they are so.
fn publish(
    directory: &Directory,
    marker: &mut Marker,
    current: &refs::Refs,
    planned: BTreeMap<String, Record>,
) -> Result<Vec<(String, gix::ObjectId)>> {
    let updates: BTreeMap<String, gix::ObjectId> = planned
        .iter()
        .map(|(name, record)| (name.clone(), record.git))
        .collect();
    current.write(&directory.path, &updates)?;
    hit(Point::RefsWritten);

    let now = refs::Refs::read(&directory.path)?;
    if let Some((name, _)) = updates.iter().find(|(name, git)| !now.is(name, **git)) {
        return Err(ExportDirError::ReadBack(format!(
            "{name} is not as written"
        )));
    }
    marker.refs.extend(planned);
    marker.pending = None;
    marker.write(&directory.path)?;
    Ok(updates.into_iter().collect())
}

/// Writes the branches of `request`, the tags that point into their history and all that
/// history to the bare git repository at `dir`, with every git id the one [`Exporter`] gives.
///
/// `dir` is made, or is empty, or was made by an earlier run, which this one adds to: only
/// what is new, and each branch only forward. It returns once what it wrote has been read
/// back.
///
/// # Errors
///
/// [`ExportDirError`]. The directory's branches and tags are then as they were.
pub async fn export_to_dir(
    repo: &ReadonlyRepo,
    dir: &Path,
    request: &ExportRequest<'_>,
) -> Result<DirExport> {
    let mut exporter = Exporter::new(repo).ok_or(ExportDirError::NotReef)?;
    let hash = gix_hash(exporter.hash);
    let originals = request
        .originals
        .map(|path| open_originals(path, hash))
        .transpose()?;
    let mut plan = Plan::make(repo, request).await?;
    // Tags of files and trees are nowhere but in the originals.
    let others = originals
        .as_ref()
        .map(|originals| tags::other_than_commits(originals, repo))
        .transpose()?
        .unwrap_or_default();
    for Other { name, target, .. } in &others.tags {
        plan.refs.insert(
            name.clone(),
            Planned {
                commit: None,
                git: Some(*target),
            },
        );
    }
    plan.missing_tags.extend(others.missing.iter().cloned());

    let directory = Directory::open(dir)?;
    let first_branch = &request.branches[0].0;
    let mut marker = match &directory.marker {
        Some(marker) if marker.hash == hash => marker.clone(),
        Some(_) => return Err(directory.occupied("it holds an export of the other git hash")),
        None => {
            let marker = Marker::new(hash);
            marker.write(&directory.path)?;
            marker
        }
    };
    hit(Point::DirectoryMade);
    directory.lay_out(hash, first_branch)?;
    let current = refs::Refs::read(&directory.path)?;
    directory.recover(&mut marker, &current)?;

    // Every refusal about the directory comes before anything is written to it.
    let have = check_refs(repo, &marker, &current, &mut plan).await?;

    let new = write_pack(
        &mut exporter,
        &mut plan,
        &have,
        originals.as_ref(),
        &others,
        &directory,
        request,
    )
    .await?;
    hit(Point::PackSynced);

    let planned: BTreeMap<String, Record> = plan
        .refs
        .into_iter()
        .filter_map(|(name, planned)| {
            let record = Record {
                git: planned.git?,
                commit: planned.commit,
            };
            Some((name, record))
        })
        .collect();
    // A pack with the name it would get is there already, and in use.
    let pack = directory.pack_directory();
    let new_pack = new.finished.as_ref().and_then(|(checksum, _)| {
        let named = pack.join(format!("pack-{checksum}.idx"));
        (!named.exists()).then(|| checksum.clone())
    });
    marker.pending = Some(Pending {
        pack: new_pack,
        refs: planned.clone(),
    });
    marker.write(&directory.path)?;
    let (installed, packed) = install(&pack, new.finished)?;
    hit(Point::PackInstalled);

    let pack_bytes = installed.as_ref().map_or(0, |_| new.bytes);
    let mut roots: Vec<gix::ObjectId> = current.values().collect();
    roots.extend(planned.values().map(|record| record.git));
    verify::read_back(&directory.path, installed.as_deref(), &packed, &roots)?;
    hit(Point::ReadBack);
    let refs = publish(&directory, &mut marker, &current, planned)?;

    Ok(DirExport {
        history: new.history,
        tag_objects: new.tag_objects,
        pack_bytes,
        refs,
        plain_tags: new.plain_tags,
        missing_tags: plan.missing_tags,
        left_out_tags: plan.left_out_tags,
    })
}

/// Refuses what would lose what is in the directory: a ref that is not as the last export
/// left it, and one the repository has not moved forward. Returns the commits whose history
/// the directory holds, and settles the tags that are there already.
async fn check_refs(
    repo: &ReadonlyRepo,
    marker: &Marker,
    current: &refs::Refs,
    plan: &mut Plan,
) -> Result<Vec<CommitId>> {
    let mut names: Vec<&str> = current.names().collect();
    names.extend(plan.refs.keys().map(String::as_str));
    names.sort_unstable();
    names.dedup();
    for name in &names {
        let below = format!("{name}/");
        let from = names.partition_point(|other| **other < *below);
        if let Some(other) = names.get(from).filter(|other| other.starts_with(&below)) {
            return Err(ExportDirError::RefClash(
                (*name).to_owned(),
                (*other).to_owned(),
            ));
        }
    }
    let index = repo.index();
    for (name, planned) in &mut plan.refs {
        let Some(record) = marker.refs.get(name) else {
            if current.holds(name) {
                return Err(ExportDirError::Moved(name.clone()));
            }
            continue;
        };
        if !current.is(name, record.git) {
            return Err(ExportDirError::Moved(name.clone()));
        }
        let forward = match (&record.commit, &planned.commit) {
            (Some(old), Some(new)) if old == new => true,
            (Some(old), Some(new)) if name.starts_with("refs/heads/") => {
                index.has_id(old).await.map_err(ExportError::Index)?
                    && index
                        .is_ancestor(old, new)
                        .await
                        .map_err(ExportError::Index)?
            }
            (None, None) => planned.git == Some(record.git),
            _ => false,
        };
        if !forward {
            return Err(ExportDirError::NotFastForward(name.clone()));
        }
        // A tag stays the object it was written as, whatever is at hand now.
        if name.starts_with("refs/tags/") {
            planned.git = Some(record.git);
        }
    }
    let mut have = Vec::new();
    for (name, record) in &marker.refs {
        // A ref somebody moved may no longer keep its objects from git's collection.
        if let Some(commit) = &record.commit
            && current.is(name, record.git)
            && index.has_id(commit).await.map_err(ExportError::Index)?
        {
            have.push(commit.clone());
        }
    }
    Ok(have)
}

/// Writes the history and the tag objects to `sink`, and completes the plan's git ids.
/// Returns what it wrote of the history, the tags written plain that may not have been, and
/// how many tag objects and what they name it wrote.
async fn write_objects(
    exporter: &mut Exporter<'_>,
    plan: &mut Plan,
    have: &[CommitId],
    originals: Option<&gix::Repository>,
    others: &tags::Others,
    sink: &mut Floor<'_>,
) -> Result<(Exported, Vec<String>, u64)> {
    let volume = sink.volume;
    sink.check().map_err(io_at(volume))?;
    let heads: Vec<CommitId> = plan
        .refs
        .values()
        .filter_map(|planned| planned.commit.clone())
        .collect();
    let history = exporter.write(&heads, have, sink).await?;

    let mut plain_tags = Vec::new();
    let mut tag_objects = 0;
    let mut put = |sink: &mut Floor<'_>, kind: Kind, id: gix::ObjectId, data: &[u8]| {
        if sink.has.has_object(id) {
            return Ok(());
        }
        tag_objects += 1;
        sink.put(kind, id, data.len() as u64, &mut &*data, None)
            .map_err(io_at(sink.volume))
    };
    // The heads are the planned commits, in the plan's order.
    let planned = plan
        .refs
        .iter_mut()
        .filter(|(_, planned)| planned.commit.is_some());
    for ((name, planned), &commit) in planned.zip(&history.heads) {
        let Some(tag) = name.strip_prefix("refs/tags/") else {
            planned.git = Some(commit);
            continue;
        };
        let annotation = originals.map(|originals| tags::annotation(originals, name, commit));
        if planned.git.is_none() {
            planned.git = Some(match &annotation {
                Some(Annotation::Whole(objects)) => {
                    // The innermost first, so that none names an object not yet written.
                    for (id, data) in objects.iter().rev() {
                        put(sink, Kind::Tag, *id, data)?;
                    }
                    objects.first().map_or(commit, |(id, _)| *id)
                }
                _ => commit,
            });
        }
        let may_have_been_annotated = !matches!(annotation, Some(Annotation::None));
        if planned.git == Some(commit) && may_have_been_annotated {
            plain_tags.push(tag.to_owned());
        }
    }
    if let Some(originals) = originals {
        for Other { objects, .. } in &others.tags {
            for (kind, id) in objects {
                if !sink.has.has_object(*id) {
                    let data = tags::read(originals, *id, *kind).ok_or_else(|| {
                        ExportDirError::ReadBack(format!("object {id} is gone from the originals"))
                    })?;
                    put(sink, *kind, *id, &data)?;
                }
            }
        }
    }
    Ok((history, plain_tags, tag_objects))
}
