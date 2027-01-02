//! [`export_to_dir`]: a Reef-backend repository written out as a new bare git repository,
//! which needs nothing of Reef to use.
//!
//! An export always makes a whole new repository, at a target that is not there yet. It is
//! written in a directory of its own beside the target, read back there, and renamed to the
//! target as the last step, so a target that holds a repository holds a whole one. Nothing
//! that another made is replaced or removed, and nothing is added to a repository somebody
//! may be using: whoever has an older export, or a host, to bring up to date exports to a new
//! directory and runs `git push` from it, and git's own rules protect what others pushed.

mod select;
mod tags;
mod unfinished;
mod verify;

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use futures::TryStreamExt as _;
use gix::bstr::ByteSlice as _;
use gix::objs::Kind;
use jj_lib::backend::CommitId;
use jj_lib::git::REMOTE_NAME_FOR_LOCAL_GIT_REPO;
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use jj_lib::revset::ResolvedRevsetExpression;

pub use self::select::{Selection, find_originals, git_pushes, select_branches};
use self::tags::Annotation;
use self::unfinished::Unfinished;
use super::pack::{PackSink, Packed, create_new};
use super::{ExportError, Exported, Exporter, GitObjectSink};
use crate::error::{Classify, ErrorKind, classify_by_source};
use crate::jj::git_check::gix_hash;
use crate::jj::migrate::free_bytes;

/// What to export to a directory.
#[derive(Clone, Copy, Debug)]
pub struct ExportRequest<'a> {
    /// The branches, each by its git name without `refs/heads/` and the commit it is at. The
    /// first one becomes `HEAD`.
    pub branches: &'a [(String, CommitId)],
    /// The git repository the repository was migrated from, when it is still here: where
    /// annotated tags, tags of files and trees, and old trees Reef cannot rewrite come from.
    pub originals: Option<&'a Path>,
    /// The free space to leave on the volume, as a migration does. A run that finds less
    /// stops.
    pub min_free_bytes: u64,
    /// The commits that are history already, such as those on the default branch or a git
    /// remote ([`select_branches`]). What the branches reach beyond them has not landed, so
    /// it is held to what the landing gate asks, whatever its origin says.
    pub history: &'a [CommitId],
    /// Set to stop the run. It then fails as [`ExportDirError::Cancelled`] and `dir` is
    /// not made.
    pub cancel: &'a AtomicBool,
}

/// What an export is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportStep {
    /// Writing objects. How many there will be is not known.
    Writing,
    /// Reading back what was written.
    ReadingBack,
}

/// How far an export has got.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExportProgress {
    /// The step.
    pub step: ExportStep,
    /// How many objects it has done.
    pub done: u64,
    /// How many there are, or 0 when that is not known.
    pub total: u64,
}

/// What an export to a directory wrote, and what whoever asked for it has to be told.
#[derive(Debug)]
pub struct DirExport {
    /// What was written of the history. [`Exported::heads`] are the branches' and tags'
    /// commits.
    pub history: Exported,
    /// How many annotated tags and objects of tags of files and trees were written.
    pub tag_objects: u64,
    /// How many bytes the pack takes.
    pub pack_bytes: u64,
    /// The branches and tags written, by full name, with what each points to.
    pub refs: Vec<(String, gix::ObjectId)>,
    /// Tags written as a plain pointer to their commit that may have had a message and a
    /// signature, which are then only in the git repository the repository was migrated
    /// from. Those that [`ExportRequest::originals`] show to have been plain are not among
    /// them, so without the originals every plain tag is.
    pub plain_tags: Vec<String>,
    /// Every ref of [`ExportRequest::originals`], and every branch and tag of the
    /// repository, its remotes' among them, that the export does not have. Without the
    /// originals nothing is known of what only they hold. Commits that no ref names are not
    /// listed: a detached `HEAD` of the originals, and a visible head of the repository
    /// with no branch.
    pub left_out: Vec<LeftOut>,
    /// What beside the target is named like an unfinished export, and was not touched. One
    /// that was killed leaves its directory there; another export may still be writing one,
    /// so it is to be deleted when none is.
    pub unfinished: Vec<PathBuf>,
}

/// A ref the export does not have.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeftOut {
    /// Its full name, with what is not UTF-8 replaced. For [`Why::KeptByJj`] a pattern, and
    /// for a ref that cannot be read at all, what reading it said.
    pub name: String,
    /// Why it is not in the export.
    pub why: Why,
}

/// Why a ref is not in an export.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Why {
    /// A branch that was not asked for.
    NotAsked,
    /// A branch of the repository that was not asked for and that the originals do not
    /// have: no git repository holds it.
    NotInOriginals,
    /// A tag whose commit is not in the history of any branch asked for.
    OutsideHistory,
    /// A tag of a commit that the repository has no tag for.
    NoTag,
    /// A branch or tag with a conflict.
    Conflicted,
    /// A tag that names another ref.
    Symbolic,
    /// It, or what it leads to, cannot be read whole.
    Unreadable,
    /// Its name is not UTF-8.
    NotUtf8,
    /// Neither a branch nor a tag of the repository's own, such as a remote's branch, notes
    /// or a stash.
    NotBranchOrTag,
    /// The refs jj keeps commits by, this many of them.
    KeptByJj(u64),
}

/// Why nothing was exported to a directory. The target is as it was.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ExportDirError {
    /// A git-backed repository, which is ordinary git already.
    #[error("this repository keeps its history in git already: push it with git")]
    NotReef,
    /// The run was told to stop.
    #[error("the export was cancelled")]
    Cancelled,
    /// A branch named by hand is not there.
    #[error("there is no bookmark {0}")]
    NoBookmark(String),
    /// A branch named by hand has a conflict, so it is at no one commit.
    #[error("the bookmark {0} is conflicted: point it at one commit first")]
    ConflictedBookmark(String),
    /// No branch was asked for, or one is at no commit.
    #[error("there is no commit to export{}", .0.as_ref().map(|name| format!(" for {name}")).unwrap_or_default())]
    NoCommit(Option<String>),
    /// Something is at the target.
    #[error(
        "{} cannot be exported to: {why}. An export makes a whole new repository: name a path \
         that is not there yet. To bring an older export or a host up to date, `git push` to \
         it from the new one",
        dir.display()
    )]
    Occupied {
        /// The directory asked for.
        dir: PathBuf,
        /// What it has instead.
        why: String,
    },
    /// git does not take the name.
    #[error("git cannot have a branch or tag named {0:?}")]
    RefName(String),
    /// git holds a ref as a file, so no ref can be a directory of another.
    #[error("git cannot have both {0} and {1}")]
    RefClash(String, String),
    /// [`ExportRequest::originals`] cannot be read as the repository's git history.
    #[error("{} cannot be read as the git repository this was migrated from: {why}", path.display())]
    Originals {
        /// The path given.
        path: PathBuf,
        /// Why not.
        why: String,
    },
    /// The volume ran out of space, or of the quota, while a file was written.
    #[error("no space left to write {}: make room, then export again", path.display())]
    NoSpace {
        /// The file.
        path: PathBuf,
        /// The failure.
        source: io::Error,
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
            Self::NoBookmark(_) => ErrorKind::NotFound,
            Self::NoCommit(_) | Self::RefName(_) | Self::RefClash(..) | Self::Originals { .. } => {
                ErrorKind::InvalidArgument
            }
            Self::Occupied { .. } | Self::ConflictedBookmark(_) => ErrorKind::Conflict,
            Self::Cancelled | Self::NoSpace { .. } | Self::LowDiskSpace { .. } => {
                ErrorKind::Unavailable
            }
            Self::ReadBack(_) => ErrorKind::Internal,
            Self::Export(error) => error.kind(),
            Self::Io { source, .. } => classify_by_source(source),
        }
    }
}

type Result<T, E = ExportDirError> = std::result::Result<T, E>;

fn io_at(path: &Path) -> impl FnOnce(io::Error) -> ExportDirError + use<'_> {
    move |source| {
        let path = path.to_owned();
        match source.kind() {
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => {
                ExportDirError::NoSpace { path, source }
            }
            _ => ExportDirError::Io { path, source },
        }
    }
}

/// A place a test can kill an export.
#[derive(Clone, Copy, Debug)]
enum Point {
    Made,
    Writing,
    Finishing,
    PackSynced,
    Written,
    ReadBack,
    Claimed,
    Published,
}

/// With the `testing` feature, the failure of a full disk at the point `REEF_EXPORT_FAIL`
/// names.
fn fail(point: Point) -> io::Result<()> {
    #[cfg(feature = "testing")]
    if std::env::var("REEF_EXPORT_FAIL").is_ok_and(|wanted| wanted == format!("{point:?}")) {
        return Err(io::ErrorKind::StorageFull.into());
    }
    let _ = point;
    Ok(())
}

/// With the `testing` feature, aborts the process at the point `REEF_EXPORT_ABORT` names.
fn hit(point: Point) {
    #[cfg(feature = "testing")]
    if std::env::var("REEF_EXPORT_ABORT").is_ok_and(|wanted| wanted == format!("{point:?}")) {
        std::process::abort();
    }
    let _ = point;
}

fn sync_directory(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

/// Writes the new file `path` and syncs it.
fn write_new(path: &Path, contents: &str) -> Result<()> {
    let written = create_new(path).and_then(|mut file| {
        file.write_all(contents.as_bytes())?;
        file.sync_all()
    });
    written.map_err(io_at(path))
}

/// The directory to export to, which is not there, and the one it is to be in.
fn target(dir: &Path) -> Result<(PathBuf, PathBuf)> {
    // Without a trailing `/` or `.`, which would follow a link.
    let target: PathBuf = dir.components().collect();
    let occupied = |why: &str| ExportDirError::Occupied {
        dir: target.clone(),
        why: why.to_owned(),
    };
    let (Some(parent), Some(_)) = (target.parent(), target.file_name()) else {
        return Err(occupied("name the directory itself"));
    };
    let parent = if parent.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        parent.to_owned()
    };
    match std::fs::symlink_metadata(&target) {
        Ok(_) => {
            return Err(occupied(
                "something is there already, and not even an empty directory is replaced",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_at(&target)(error)),
    }
    Ok((target, parent))
}

/// The pack being written, which keeps the disk's floor.
struct Floor<'a> {
    pack: PackSink,
    volume: &'a Path,
    min_free: u64,
    /// Bytes of the pack at the last look at the disk.
    looked: u64,
    objects: u64,
    low: Option<u64>,
    cancel: &'a AtomicBool,
    progress: &'a mut dyn FnMut(ExportProgress),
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
        // The first, so that a run says at once that it writes.
        if self.objects == 1 || self.objects.is_multiple_of(1000) {
            (self.progress)(ExportProgress {
                step: ExportStep::Writing,
                done: self.objects,
                total: 0,
            });
        }
        if self.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::other("the export was cancelled"));
        }
        if self.objects == 1 {
            hit(Point::Writing);
            fail(Point::Writing)?;
        }
        Ok(())
    }
}

/// What a ref of the export stands for.
enum Source {
    /// A commit of the repository.
    Commit(CommitId),
    /// An object only the originals have, such as a tag of a file.
    Object(gix::ObjectId),
}

/// What `repo` has for the branches and tags of `request`.
struct Plan {
    refs: BTreeMap<String, Source>,
    left_out: Vec<LeftOut>,
}

impl Plan {
    async fn make(repo: &ReadonlyRepo, request: &ExportRequest<'_>) -> Result<Self> {
        let root = repo.store().root_commit_id();
        let mut refs = BTreeMap::new();
        for (name, commit) in request.branches {
            if commit == root {
                return Err(ExportDirError::NoCommit(Some(name.clone())));
            }
            let name = full_name("refs/heads/", name)?;
            refs.insert(name, Source::Commit(commit.clone()));
        }
        if refs.is_empty() {
            return Err(ExportDirError::NoCommit(None));
        }
        let mut left_out = Vec::new();
        for (name, target) in repo.view().local_bookmarks() {
            let name = format!("refs/heads/{}", name.as_str());
            if refs.contains_key(&name) {
                continue;
            }
            let why = if target.as_normal().is_some() {
                Why::NotAsked
            } else {
                Why::Conflicted
            };
            left_out.push(LeftOut { name, why });
        }
        left_out.extend(remote_refs(repo));
        let mut tags = Vec::new();
        for (name, target) in repo.view().local_tags() {
            let name = format!("refs/tags/{}", name.as_str());
            match target.as_normal() {
                Some(commit) => tags.push((name, commit.clone())),
                None => left_out.push(LeftOut {
                    name,
                    why: Why::Conflicted,
                }),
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
        for (name, commit) in tags {
            if commit != *root && reached.contains(&commit) {
                full_name("", &name)?;
                refs.insert(name, Source::Commit(commit));
            } else {
                left_out.push(LeftOut {
                    name,
                    why: Why::OutsideHistory,
                });
            }
        }
        Ok(Self { refs, left_out })
    }

    /// Adds what the originals alone have and names what the export will not have, then
    /// refuses names that git cannot hold together.
    fn survey(
        &mut self,
        originals: Option<&gix::Repository>,
    ) -> Result<Vec<(Kind, gix::ObjectId)>> {
        let mut objects = Vec::new();
        if let Some(originals) = originals {
            let exported = self.refs.keys().map(String::as_str).collect();
            let settled: BTreeSet<&str> = self
                .left_out
                .iter()
                .map(|left| left.name.as_str())
                .collect();
            // A branch not asked for that the originals lack is in no git repository, and
            // one whose name git does not take cannot be in one.
            let only_here: Vec<usize> = (0..self.left_out.len())
                .filter(|&n| {
                    let left = &self.left_out[n];
                    left.why == Why::NotAsked
                        && (full_name("", &left.name).is_err()
                            || matches!(originals.try_find_reference(&left.name), Ok(None)))
                })
                .collect();
            let found = tags::survey(originals, &exported, &settled)?;
            for n in only_here {
                self.left_out[n].why = Why::NotInOriginals;
            }
            self.left_out.extend(found.left_out);
            for (name, target) in found.tags {
                self.refs.insert(name, Source::Object(target));
            }
            objects = found.objects;
        }
        self.left_out.sort_by(|a, b| a.name.cmp(&b.name));
        for name in self.refs.keys() {
            let below = format!("{name}/");
            if let Some((other, _)) = self.refs.range(below.clone()..).next()
                && other.starts_with(&below)
            {
                return Err(ExportDirError::RefClash(name.clone(), other.clone()));
            }
        }
        Ok(objects)
    }
}

/// Finishes the pack `sink` wrote at `temporary`, with its index, and gives both the names
/// git reads.
fn name_pack(
    sink: PackSink,
    directory: &Path,
    temporary: &Path,
) -> Result<(gix::ObjectId, Vec<Packed>)> {
    let index = directory.join("tmp_idx");
    fail(Point::Finishing).map_err(io_at(temporary))?;
    let (pack, objects) = sink.finish(&index).map_err(io_at(temporary))?;
    for (from, extension) in [(temporary, "pack"), (&index, "idx")] {
        let named = directory.join(format!("pack-{pack}.{extension}"));
        std::fs::rename(from, &named).map_err(io_at(&named))?;
    }
    hit(Point::PackSynced);
    Ok((pack, objects))
}

/// Why the repository written could not be given its name.
fn not_published(target: &Path, error: io::Error) -> ExportDirError {
    if unfinished::is_occupied(&error) {
        return ExportDirError::Occupied {
            dir: target.to_owned(),
            why: "something was put there while this export ran".to_owned(),
        };
    }
    io_at(target)(error)
}

/// The commits the branches of `request` reach and its history does not.
async fn not_history(
    repo: &ReadonlyRepo,
    request: &ExportRequest<'_>,
) -> Result<HashSet<CommitId>> {
    let heads = request.branches.iter().map(|(_, id)| id.clone()).collect();
    ResolvedRevsetExpression::commits(request.history.to_vec())
        .range(&ResolvedRevsetExpression::commits(heads))
        .evaluate(repo)
        .map_err(backend)?
        .stream()
        .try_collect()
        .await
        .map_err(backend)
}

/// The branches and tags the repository holds for its remotes, each by the name git gives
/// it. Not those of jj's own `git` remote, which are the local ones again. An export has
/// none of them.
fn remote_refs(repo: &ReadonlyRepo) -> Vec<LeftOut> {
    let view = repo.view();
    let branches = view
        .all_remote_bookmarks()
        .map(|found| ("refs/remotes", found));
    let tags = view
        .all_remote_tags()
        .map(|found| ("refs/jj/remote-tags", found));
    branches
        .chain(tags)
        .filter(|(_, (symbol, reference))| {
            symbol.remote != REMOTE_NAME_FOR_LOCAL_GIT_REPO && reference.target.is_present()
        })
        .map(|(prefix, (symbol, reference))| LeftOut {
            name: format!(
                "{prefix}/{}/{}",
                symbol.remote.as_str(),
                symbol.name.as_str()
            ),
            why: if reference.target.as_normal().is_some() {
                Why::NotBranchOrTag
            } else {
                Why::Conflicted
            },
        })
        .collect()
}

fn backend(error: impl std::error::Error + Send + Sync + 'static) -> ExportDirError {
    ExportError::Backend(crate::jj::git_check::other(error)).into()
}

/// `prefix` and `name` as one full ref name, if git takes it.
fn full_name(prefix: &str, name: &str) -> Result<String> {
    let full = format!("{prefix}{name}");
    if gix::validate::reference::name(full.as_bytes().as_bstr()).is_err() {
        return Err(ExportDirError::RefName(full));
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

/// Makes `dir`, which is empty, a bare repository with `HEAD` on the branch `head`, and
/// returns the files it wrote.
fn lay_out(dir: &Path, hash: gix::hash::Kind, head: &str) -> Result<Vec<(&'static str, String)>> {
    for name in [
        "objects",
        "objects/info",
        "objects/pack",
        "refs",
        "refs/heads",
        "refs/tags",
    ] {
        let path = dir.join(name);
        std::fs::create_dir(&path).map_err(io_at(&path))?;
    }
    let config = match hash {
        gix::hash::Kind::Sha256 => {
            "[core]\n\trepositoryformatversion = 1\n\tfilemode = true\n\tbare = true\n\
             [extensions]\n\tobjectformat = sha256\n"
        }
        _ => "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = true\n",
    };
    let files = vec![
        ("config", config.to_owned()),
        ("HEAD", format!("ref: refs/heads/{head}\n")),
    ];
    for (name, contents) in &files {
        write_new(&dir.join(name), contents)?;
    }
    Ok(files)
}

/// Syncs the directories of the repository at `dir`, whose files are synced already.
fn sync_repository(dir: &Path) -> Result<()> {
    for name in [
        "objects/info",
        "objects/pack",
        "objects",
        "refs/heads",
        "refs/tags",
        "refs",
        "",
    ] {
        let path = dir.join(name);
        sync_directory(&path).map_err(io_at(&path))?;
    }
    Ok(())
}

/// What was written to a repository's pack.
struct Written {
    history: Exported,
    refs: Vec<(String, gix::ObjectId)>,
    plain_tags: Vec<String>,
    tag_objects: u64,
}

/// Writes the history, the tag objects and what only the originals have to `sink`, the pack
/// at `path`. The exporter's ids go with it: the read-back takes none of them.
async fn write_objects(
    mut exporter: Exporter<'_>,
    plan: &Plan,
    originals: Option<&gix::Repository>,
    others: &[(Kind, gix::ObjectId)],
    sink: &mut Floor<'_>,
    path: &Path,
) -> Result<Written> {
    let volume = sink.volume;
    sink.check().map_err(io_at(volume))?;
    let mut names = Vec::new();
    let mut heads = Vec::new();
    let mut refs = Vec::new();
    for (name, source) in &plan.refs {
        match source {
            Source::Commit(commit) => {
                names.push(name);
                heads.push(commit.clone());
            }
            Source::Object(object) => refs.push((name.clone(), *object)),
        }
    }
    let history = exporter
        .write(&heads, &[], sink)
        .await
        .map_err(|error| match error {
            ExportError::Write(source) => io_at(path)(source),
            error => error.into(),
        })?;
    drop(exporter);

    let history_objects = sink.pack.objects();
    let put = |sink: &mut Floor<'_>, kind: Kind, id: gix::ObjectId, data: &[u8]| {
        sink.put(kind, id, data.len() as u64, &mut &*data, None)
            .map_err(io_at(path))
    };
    let mut plain_tags = Vec::new();
    for (name, &commit) in names.into_iter().zip(&history.heads) {
        let mut git = commit;
        if let Some(tag) = name.strip_prefix("refs/tags/") {
            match originals.map(|originals| tags::annotation(originals, name, commit)) {
                Some(Annotation::Plain) => {}
                Some(Annotation::Whole(objects)) => {
                    // The innermost first, so that none names an object not yet written.
                    for (id, data) in objects.iter().rev() {
                        put(sink, Kind::Tag, *id, data)?;
                    }
                    git = objects.first().map_or(commit, |(id, _)| *id);
                }
                Some(Annotation::Unknown) | None => plain_tags.push(tag.to_owned()),
            }
        }
        refs.push((name.clone(), git));
    }
    // `packed-refs` says it is sorted.
    refs.sort();
    if let Some(originals) = originals {
        for (kind, id) in others {
            let data = tags::read(originals, *id, *kind).ok_or_else(|| {
                ExportDirError::ReadBack(format!("object {id} is gone from the originals"))
            })?;
            put(sink, *kind, *id, &data)?;
        }
    }
    Ok(Written {
        history,
        refs,
        plain_tags,
        // Those the pack did not hold already.
        tag_objects: (sink.pack.objects() - history_objects) as u64,
    })
}

/// Writes the branches of `request`, the tags that point into their history and all that
/// history to a new bare git repository at `dir`, with every git id the one [`Exporter`]
/// gives.
///
/// `dir` does not exist. It returns once the repository has been read back and is at `dir`.
/// `progress` is told how far it has got. It blocks its thread throughout.
///
/// # Errors
///
/// [`ExportDirError`]. `dir` is then as it was. A run that is killed as its last step can
/// leave an empty directory there.
pub async fn export_to_dir(
    repo: &ReadonlyRepo,
    dir: &Path,
    request: &ExportRequest<'_>,
    progress: &mut dyn FnMut(ExportProgress),
) -> Result<DirExport> {
    let cancelled = || {
        if request.cancel.load(Ordering::Relaxed) {
            Err(ExportDirError::Cancelled)
        } else {
            Ok(())
        }
    };
    let mut exporter = Exporter::new(repo).ok_or(ExportDirError::NotReef)?;
    let hash = gix_hash(exporter.hash);
    let originals = request
        .originals
        .map(|path| open_originals(path, hash))
        .transpose()?;
    if let Some(originals) = &originals {
        exporter.add_originals(originals.clone());
    }
    let (target, parent) = target(dir)?;
    let mut plan = Plan::make(repo, request).await?;
    exporter.hold_to_the_gate(not_history(repo, request).await?);
    let others = plan.survey(originals.as_ref())?;
    cancelled()?;

    let work = Unfinished::beside(&parent).map_err(io_at(&parent))?;
    let repository = work.repository();
    let mut files = lay_out(&repository, hash, &request.branches[0].0)?;
    hit(Point::Made);

    let pack_directory = repository.join("objects/pack");
    let temporary = pack_directory.join("tmp_pack");
    let mut sink = Floor {
        pack: PackSink::create(&temporary, hash).map_err(io_at(&temporary))?,
        volume: &parent,
        min_free: request.min_free_bytes,
        looked: 0,
        objects: 0,
        low: None,
        cancel: request.cancel,
        progress,
    };
    let written = write_objects(
        exporter,
        &plan,
        originals.as_ref(),
        &others,
        &mut sink,
        &temporary,
    )
    .await;
    let written = match (written, sink.low) {
        (Ok(written), _) => written,
        (Err(_), Some(free)) => {
            return Err(ExportDirError::LowDiskSpace {
                free,
                floor: request.min_free_bytes,
            });
        }
        (Err(error), None) => {
            cancelled()?;
            return Err(error);
        }
    };
    let progress = sink.progress;
    let pack_bytes = sink.pack.written();
    let (pack, objects) = name_pack(sink.pack, &pack_directory, &temporary)?;

    let mut packed_refs = "# pack-refs with: sorted \n".to_owned();
    for (name, id) in &written.refs {
        let _ = writeln!(packed_refs, "{id} {name}");
    }
    write_new(&repository.join("packed-refs"), &packed_refs)?;
    files.push(("packed-refs", packed_refs));
    hit(Point::Written);

    let roots: Vec<gix::ObjectId> = written.refs.iter().map(|(_, id)| *id).collect();
    verify::read_back(
        &repository,
        &files,
        pack,
        &objects,
        &roots,
        request.cancel,
        progress,
    )?;
    sync_repository(&repository)?;
    hit(Point::ReadBack);
    // The last look: what follows is the rename to the target.
    cancelled()?;

    let unfinished = work
        .publish(&target, &parent)
        .map_err(|error| not_published(&target, error))?;

    Ok(DirExport {
        history: written.history,
        tag_objects: written.tag_objects,
        pack_bytes,
        refs: written.refs,
        plain_tags: written.plain_tags,
        left_out: plan.left_out,
        unfinished,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn floor(dir: &Path) -> Floor<'_> {
        let mut floor = Floor {
            pack: PackSink::create(&dir.join("pack"), gix::hash::Kind::Sha1).unwrap(),
            volume: dir,
            min_free: 0,
            looked: 0,
            objects: 0,
            low: None,
            cancel: Box::leak(Box::default()),
            progress: Box::leak(Box::new(|_| {})),
        };
        floor.check().unwrap();
        // The disk is under the floor from here on.
        floor.min_free = u64::MAX;
        floor
    }

    fn put(floor: &mut Floor<'_>, content: &[u8]) -> io::Result<()> {
        let id = gix::objs::compute_hash(gix::hash::Kind::Sha1, Kind::Blob, content).unwrap();
        floor.put(Kind::Blob, id, content.len() as u64, &mut &*content, None)
    }

    /// The disk is looked at while a run writes, not only before it.
    #[test]
    fn a_disk_that_fills_during_a_run_stops_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut by_count = floor(dir.path());
        for n in 1..1000u32 {
            put(&mut by_count, &n.to_le_bytes()).unwrap();
        }
        let stopped = put(&mut by_count, b"the thousandth").unwrap_err();
        assert_eq!(stopped.kind(), io::ErrorKind::StorageFull);
        assert!(by_count.low.is_some());

        std::fs::remove_file(dir.path().join("pack")).unwrap();
        let mut by_size = floor(dir.path());
        // Bytes that do not compress, so that the pack grows past the step.
        let mut state = 1u64;
        let large: Vec<u8> = std::iter::repeat_with(|| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state.to_le_bytes()
        })
        .take((64 << 20) / 8 + 1)
        .flatten()
        .collect();
        put(&mut by_size, &large).unwrap();
        let stopped = put(&mut by_size, b"after it").unwrap_err();
        assert_eq!(stopped.kind(), io::ErrorKind::StorageFull);
    }
}
