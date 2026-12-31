//! What a restore does to a colocated repository's `.git` and to the submodules' git
//! directories in it (ADR 0020): no damaged file of the backup stands where a good one could,
//! and no commit loses its only name.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use gix::objs::Exists as _;
use reef_client::build::shell_quote;

use super::Staging;
use crate::maintenance::backup::{
    Bad, Existing, Named, intact, named_by_content, temporary_for, walk_copy,
};

/// Where a restore keeps what it moves or removes a ref from: `refs/reef/replaced/<time>/`.
const REPLACED: &str = "refs/reef/replaced";

/// The largest file, other than the refs, that is read for the commits it names.
const NAME_FILE_MAX: u64 = 4 << 20;

/// Refs of one git directory that restores moved or removed, and keeps. Nothing of Reef's
/// removes them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedRefs {
    /// The git directory they are in.
    pub git_dir: PathBuf,
    /// `refs/reef/replaced/<time>`, one for each restore.
    pub under: PathBuf,
    /// How many are under it.
    pub refs: usize,
}

/// What restoring a `.git` found, for the report.
#[derive(Default)]
pub(super) struct GitRestored {
    /// Damaged files of the backup, where the repository's own were kept.
    pub damaged: Vec<PathBuf>,
    /// Damaged files of the backup not restored, though the repository has none of the name.
    pub not_restored: Vec<PathBuf>,
    pub warnings: Vec<String>,
    pub saved: Vec<SavedRefs>,
}

impl GitRestored {
    /// Adds what restoring another repository's `.git` found.
    pub(super) fn add(&mut self, other: GitRestored) {
        self.damaged.extend(other.damaged);
        self.not_restored.extend(other.not_restored);
        self.warnings.extend(other.warnings);
        self.saved.extend(other.saved);
    }
}

/// A colocated repository's `.git` from `held`, its backup directory: created whole if
/// missing (without git's index, which jj's next colocated command writes); otherwise the
/// copy's objects added (none removed) and everything else of the copy (loose refs,
/// `packed-refs`, `HEAD`, `config`) written over, except the links in `kept` and the reflogs
/// that are there. Loose refs the copy lacks are left alone; a ref only in the live
/// `packed-refs` is replaced with the copy's file. What a ref or `HEAD` named before is kept
/// under [`REPLACED`]. Without a `stamp`, nothing is changed.
pub(super) fn restore_git(
    held: &Path,
    to: &Path,
    kept: &[PathBuf],
    stamp: Option<u128>,
) -> io::Result<GitRestored> {
    let from = held.join("git");
    let write = stamp.is_some();
    #[cfg(feature = "testing")]
    if write {
        crate::testing::before_copy(&from);
    }
    let mut done = GitRestored::default();
    // A backup gone by now copies nothing here: the restore looks for it again at its end.
    if !from.is_dir() {
        return Ok(done);
    }
    let fresh = fs::symlink_metadata(to).is_err();
    // A new `.git` is made whole before it has its name, so that a restore run again after a
    // kill finds none and treats its damaged files as the first did.
    let staged = stamp
        .filter(|_| fresh)
        .and_then(|stamp| staging_dir(to, stamp));
    let mut staging = Staging::default();
    staging.0.extend(staged.clone());
    let into = staged.as_deref().unwrap_or(to);

    let dirs = git_dirs(&from)?;
    refuse_reftable(&from, into, &dirs)?;
    let existing = if fresh {
        Existing::Create
    } else {
        Existing::Repair
    };
    // What the walk of the whole directory leaves alone. `kept` names paths below `from`,
    // none of them below an `objects`.
    let mut apart: Vec<PathBuf> = kept
        .iter()
        .filter_map(|path| path.strip_prefix("git").ok())
        .map(Path::to_owned)
        .collect();
    for dir in &dirs {
        let objects = dir.join("objects");
        // A submodule's behind a link, in the backup or live, is left to the walk below,
        // which refuses to write outside `into`.
        let linked = |path: PathBuf| fs::symlink_metadata(path).is_ok_and(|at| at.is_symlink());
        if !dir.as_os_str().is_empty()
            && objects
                .ancestors()
                .any(|at| linked(from.join(at)) || linked(into.join(at)))
        {
            continue;
        }
        let copied = walk_copy(
            &from.join(&objects),
            &into.join(&objects),
            &[],
            &[],
            existing,
            write,
        )?;
        for (path, bad) in copied.bad {
            done.name(&from, to, dir, &objects.join(path), bad);
        }
        apart.push(objects);
    }
    // A submodule's and a linked worktree's reflog names commits too: one that is there is
    // kept, as the top one is, which no backup has.
    for dir in dirs.iter().cloned().chain(worktrees(&from)?) {
        let logs = dir.join("logs");
        if from.join(&logs).is_dir() && !logs.ancestors().any(|at| from.join(at).is_symlink()) {
            walk_copy(
                &from.join(&logs),
                &into.join(&logs),
                &[],
                &[],
                Existing::Keep,
                write,
            )?;
            apart.push(logs);
        }
    }
    let mut saved = Vec::new();
    for dir in dirs.iter().filter(|dir| !fresh && to.join(dir).is_dir()) {
        saved.push(Saved::before(
            &from.join(dir),
            &below(to, dir),
            stamp,
            &mut done.warnings,
        )?);
    }
    let apart: Vec<&Path> = apart.iter().map(PathBuf::as_path).collect();
    walk_copy(&from, into, &[], &apart, Existing::Replace, write)?;
    if !write {
        return Ok(done);
    }
    for saved in saved {
        saved.drop_unmoved()?;
    }
    if let Some(staged) = &staged {
        fs::rename(staged, to)?;
    }
    for dir in &dirs {
        let git = below(to, dir);
        for file in listings(&git.join("objects")) {
            if !intact(&file, Named::Listing) {
                done.warnings.push(format!(
                    "{} is damaged and was kept: `{}` writes it again",
                    file.display(),
                    rebuild(&git, &file)
                ));
            }
        }
        done.saved.extend(saved_in(&git)?);
    }
    Ok(done)
}

impl GitRestored {
    /// Records `file`, below the backup's and the live git directory `from` and `to`, which
    /// is damaged; `dir` is the git directory in them that has it.
    fn name(&mut self, from: &Path, to: &Path, dir: &Path, file: &Path, bad: Bad) {
        let git = below(to, dir);
        let (held, live) = (from.join(file), to.join(file));
        let extension = file.extension().and_then(OsStr::to_str);
        let gitdir = shell_quote(&git.display().to_string());
        match bad {
            Bad::Kept => self.damaged.push(held),
            Bad::Absent => {
                let way_back = match extension {
                    Some("pack") => format!(
                        "The backup still holds it: `git --git-dir={gitdir} unpack-objects -r < {}` recovers what is whole in it",
                        shell_quote(&held.display().to_string())
                    ),
                    Some("idx") if live.with_extension("pack").exists() => {
                        format!("`{}` writes it again", index_pack(&git, &live))
                    }
                    Some("idx" | "rev") => "git does not need it".to_owned(),
                    _ if extension == Some("graph")
                        || file.ends_with("multi-pack-index")
                        || file.ends_with("commit-graph") =>
                    {
                        format!("`{}` writes it again", rebuild(&git, &live))
                    }
                    _ => "A remote or another clone may still have the object".to_owned(),
                };
                self.warnings.push(format!(
                    "{} is damaged and was not restored, and the repository has no file of that name. {way_back}",
                    held.display()
                ));
                self.not_restored.push(held);
            }
            Bad::Restored => {
                let next = if extension == Some("idx") && held.with_extension("pack").exists() {
                    format!("`{}` writes it again", index_pack(&git, &live))
                } else {
                    format!("check it with `git --git-dir={gitdir} fsck`")
                };
                self.warnings.push(format!(
                    "{} is damaged in the backup and was restored all the same, since there is no other copy of it and git reads what is whole: {next}",
                    live.display()
                ));
            }
        }
    }
}

/// `dir`, which may be empty, below `at`, without the separator a plain join would end with.
fn below(at: &Path, dir: &Path) -> PathBuf {
    at.join(dir).components().collect()
}

/// The command that writes the index `index` again. It writes over a damaged one, which
/// stays where the pack is too damaged to be indexed.
fn index_pack(git: &Path, index: &Path) -> String {
    format!(
        "git --git-dir={} index-pack {}",
        shell_quote(&git.display().to_string()),
        shell_quote(&index.with_extension("pack").display().to_string())
    )
}

/// The command that writes `file`, a [`Named::Listing`] of the git directory `git`, again.
/// git reads the one it is about to replace, and fails on a damaged one, so it is removed
/// first.
fn rebuild(git: &Path, file: &Path) -> String {
    let remove = format!("rm -f {}", shell_quote(&file.display().to_string()));
    let git = format!("git --git-dir={}", shell_quote(&git.display().to_string()));
    match file.extension().and_then(OsStr::to_str) {
        Some("graph") => {
            format!("{remove} && {git} commit-graph write --reachable --split=replace")
        }
        _ if file.ends_with("multi-pack-index") => {
            format!("{remove} && {git} multi-pack-index write")
        }
        _ => format!("{remove} && {git} commit-graph write --reachable"),
    }
}

/// The files of `objects` that git can write again from the others, and that end with their
/// own checksum.
fn listings(objects: &Path) -> Vec<PathBuf> {
    let split = fs::read_dir(objects.join("info/commit-graphs"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path());
    ["pack/multi-pack-index", "info/commit-graph"]
        .into_iter()
        .map(|file| objects.join(file))
        .chain(split)
        .filter(|file| {
            let below = file.strip_prefix(objects).unwrap_or(file);
            file.is_file() && matches!(named_by_content(below), Some(Named::Listing))
        })
        .collect()
}

/// Where a new `.git` at `to` is put together: in the `.jj` beside it, which jj does not
/// snapshot, when a rename from there reaches `to`.
fn staging_dir(to: &Path, stamp: u128) -> Option<PathBuf> {
    let root = to.parent()?;
    let jj = root.join(".jj");
    let device = |path: &Path| fs::metadata(path).map(|at| at.dev()).ok();
    (device(&jj).is_some() && device(&jj) == device(root))
        .then(|| jj.join(format!("git.restore-{stamp}")))
}

/// The git directories at `git`, by their paths below it: itself, and each submodule's,
/// those of linked worktrees included.
fn git_dirs(git: &Path) -> io::Result<Vec<PathBuf>> {
    let mut dirs = vec![PathBuf::new()];
    for of in std::iter::once(PathBuf::new()).chain(worktrees(git)?) {
        submodules(git, &git.join(of).join("modules"), &mut dirs)?;
    }
    Ok(dirs)
}

/// Adds to `dirs` the git directories under `modules`, by their paths below `git`.
fn submodules(git: &Path, modules: &Path, dirs: &mut Vec<PathBuf>) -> io::Result<()> {
    if !modules.is_dir() {
        return Ok(());
    }
    let is_git =
        |dir: &Path| fs::symlink_metadata(dir.join("HEAD")).is_ok() && dir.join("objects").is_dir();
    let walk = walkdir::WalkDir::new(modules)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| {
            let inner = ["objects", "refs", "logs"]
                .iter()
                .any(|name| entry.file_name() == *name);
            !(inner && entry.path().parent().is_some_and(is_git))
        });
    for entry in walk {
        let entry = entry?;
        if entry.file_type().is_dir() && is_git(entry.path()) {
            dirs.extend(entry.path().strip_prefix(git).ok().map(Path::to_owned));
        }
    }
    Ok(())
}

/// The linked worktrees' directories at `git`, by their paths below it.
fn worktrees(git: &Path) -> io::Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(git.join("worktrees")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    entries
        .map(|entry| Ok(Path::new("worktrees").join(entry?.file_name())))
        .collect()
}

/// git's reftable format keeps refs where this cannot read them, so what a restore would
/// replace there could not be kept: refused unless the backup holds the same tables.
fn refuse_reftable(from: &Path, to: &Path, dirs: &[PathBuf]) -> io::Result<()> {
    for dir in dirs {
        let list = dir.join("reftable/tables.list");
        if let Some(live) = read_if_there(&to.join(&list))?
            && read_if_there(&from.join(&list))? != Some(live)
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "{} is in git's reftable format, which reef cannot read to keep what it would replace",
                    to.join(list).display()
                ),
            ));
        }
    }
    Ok(())
}

fn read_if_there(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// The object id that `line` begins with.
fn object(line: &[u8]) -> Option<gix::ObjectId> {
    let hex = line.split(u8::is_ascii_whitespace).next()?;
    let id = gix::ObjectId::from_hex(hex).ok()?;
    (!id.is_null()).then_some(id)
}

/// What the files of a git directory name, by ref name, or by file name and line. `None`
/// where there is no object to read: a symbolic ref, or a damaged one.
type Names = BTreeMap<PathBuf, Option<gix::ObjectId>>;

/// The refs of the git directory `git`, packed and loose, and what its `files` name.
fn names(git: &Path, files: &[PathBuf]) -> io::Result<Names> {
    let mut names = Names::new();
    let packed = read_if_there(&git.join("packed-refs"))?.unwrap_or_default();
    for line in packed.split(|byte| *byte == b'\n') {
        let mut words = line.splitn(2, |byte| *byte == b' ');
        if let (Some(id), Some(name)) = (words.next().and_then(object), words.next())
            && name.starts_with(b"refs/")
        {
            names.insert(PathBuf::from(OsStr::from_bytes(name)), Some(id));
        }
    }
    let refs = git.join("refs");
    for entry in walkdir::WalkDir::new(&refs).follow_links(true) {
        let path = match entry {
            Ok(entry) if entry.file_type().is_dir() => continue,
            Ok(entry) => entry.into_path(),
            // A link to nothing: a symbolic ref to a packed one, for example.
            Err(error)
                if error
                    .io_error()
                    .is_some_and(|it| it.kind() == io::ErrorKind::NotFound) =>
            {
                match error.path() {
                    Some(path) if path != refs => path.to_owned(),
                    _ => continue,
                }
            }
            Err(error) => return Err(error.into()),
        };
        let lock_or_temporary = path.extension().is_some_and(|it| it == "lock")
            || path
                .file_name()
                .is_some_and(|name| name.as_bytes().starts_with(b".tmp"));
        if lock_or_temporary {
            continue;
        }
        let symbolic = fs::read_link(&path).is_ok_and(|to| to.starts_with("refs"));
        let id = if symbolic {
            None
        } else {
            read_if_there(&path)?.as_deref().and_then(object)
        };
        if let Ok(name) = path.strip_prefix(git) {
            names.insert(name.to_owned(), id);
        }
    }
    for file in files {
        let bytes = read_if_there(&git.join(file))?.unwrap_or_default();
        for (line, text) in bytes.split(|byte| *byte == b'\n').enumerate() {
            if let Some(id) = object(text) {
                let mut name = file.clone().into_os_string();
                if line > 0 {
                    name.push(format!("-{}", line + 1));
                }
                names.insert(name.into(), Some(id));
            }
        }
    }
    Ok(names)
}

/// The files of the backup's git directory `from`, other than its refs, that will go over
/// other bytes in `to`: `HEAD`, `ORIG_HEAD`, a linked worktree's `HEAD` and the like may be
/// all that names a commit.
fn replaced_files(from: &Path, to: &Path) -> io::Result<Vec<PathBuf>> {
    let walk = walkdir::WalkDir::new(from)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| {
            let apart: &[&str] = match entry.depth() {
                1 => &[
                    "objects",
                    "refs",
                    "modules",
                    "lfs",
                    "logs",
                    "index",
                    "packed-refs",
                ],
                _ => &["logs"],
            };
            !apart.iter().any(|name| entry.file_name() == *name)
        });
    let mut files = Vec::new();
    for entry in walk {
        let entry = entry?;
        let Ok(file) = entry.path().strip_prefix(from) else {
            continue;
        };
        let live = to.join(file);
        // Only a live file of its own names something here; a link is a symbolic ref, or
        // leads somewhere the restore does not write. No file that names a commit is near
        // this large, and `git-annex` keeps ones that are.
        let small_file = fs::symlink_metadata(&live)
            .is_ok_and(|live| live.is_file() && live.len() <= NAME_FILE_MAX);
        if entry.file_type().is_dir() || !small_file {
            continue;
        }
        // The backup's can be a link, as `HEAD` is with `core.preferSymlinkRefs`.
        if !entry.file_type().is_file() || fs::read(&live)? != fs::read(entry.path())? {
            files.push(file.to_owned());
        }
    }
    Ok(files)
}

/// What was saved of one git directory before its files were written over.
struct Saved {
    git: PathBuf,
    /// This restore's `refs/reef/replaced/<time>`.
    under: PathBuf,
    files: Vec<PathBuf>,
    /// Each name saved, what it named, and the ref that now names it too.
    refs: Vec<(PathBuf, gix::ObjectId, PathBuf)>,
}

impl Saved {
    /// Writes a ref for each name of `git` that the backup's `from` does not have with the
    /// same object, before anything is written over. A ref already below [`REPLACED`] is
    /// written under its own name, so that it outlives the `packed-refs` it may be in.
    fn before(
        from: &Path,
        git: &Path,
        stamp: Option<u128>,
        warnings: &mut Vec<String>,
    ) -> io::Result<Saved> {
        let files = replaced_files(from, git)?;
        let before = names(git, &files)?;
        let backup = names(from, &files)?;
        let under = Path::new(REPLACED).join(stamp.unwrap_or_default().to_string());
        let mut saved = Saved {
            git: git.to_owned(),
            under,
            files,
            refs: Vec::new(),
        };
        // Without a stamp this only finds what cannot be read, before anything changes.
        if stamp.is_none() {
            return Ok(saved);
        }
        let mut objects = None;
        for (name, id) in before {
            let Some(id) = id else { continue };
            if backup.get(&name) == Some(&Some(id)) {
                continue;
            }
            let objects = match &mut objects {
                Some(objects) => objects,
                empty => empty.insert(object_store(git, id.kind())?),
            };
            // A ref to an object that is not there stops git from working at all.
            if !objects.exists(&id) {
                warnings.push(format!(
                    "{} of {} named {id}, which the repository does not have, so no ref was kept for it",
                    name.display(),
                    git.display()
                ));
                continue;
            }
            let wanted = if name.starts_with(REPLACED) {
                name.clone()
            } else {
                saved.under.join(name.strip_prefix("refs").unwrap_or(&name))
            };
            let at = write_ref(git, &wanted, &saved.under, id, saved.refs.len())?;
            saved.refs.push((name, id, at));
        }
        Ok(saved)
    }

    /// Removes each ref this restore made for a name that still names the same object.
    fn drop_unmoved(self) -> io::Result<()> {
        if self.refs.is_empty() {
            return Ok(());
        }
        let after = names(&self.git, &self.files)?;
        let ours = self.git.join(&self.under);
        for (name, id, at) in self.refs {
            if !at.starts_with(&ours) || after.get(&name) != Some(&Some(id)) {
                continue;
            }
            match fs::remove_file(&at) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
            let empty = self.git.join("refs/reef");
            for dir in at.ancestors().skip(1) {
                if !dir.starts_with(&empty) || fs::remove_dir(dir).is_err() {
                    break;
                }
            }
        }
        Ok(())
    }
}

fn object_store(git: &Path, kind: gix::hash::Kind) -> io::Result<gix::odb::Handle> {
    let options = gix::odb::store::init::Options {
        // A damaged one must not hide what the packs hold.
        use_multi_pack_index: false,
        ..Default::default()
    };
    gix::odb::at_opts(git.join("objects"), kind, None, options)
}

/// Writes the ref `name` of `git` for `id`, whole or not at all, and returns its file. Where
/// that path is taken (names that differ only in case, or one inside another, on some
/// filesystems and in `packed-refs`), `<under>/other-<n>` is used.
fn write_ref(
    git: &Path,
    name: &Path,
    under: &Path,
    id: gix::ObjectId,
    taken: usize,
) -> io::Result<PathBuf> {
    let line = format!("{id}\n");
    let others = (1..=taken + 1).map(|n| under.join(format!("other-{n}")));
    let mut failed = io::Error::from(io::ErrorKind::AlreadyExists);
    for name in std::iter::once(name.to_owned()).chain(others) {
        let at = git.join(name);
        let parent = at.parent().unwrap_or(git);
        if let Err(error) = fs::create_dir_all(parent) {
            failed = error;
            continue;
        }
        match fs::read(&at) {
            Ok(there) if there == line.as_bytes() => return Ok(at),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let written = temporary_for(git, &at)?;
                fs::write(&written, &line)?;
                fs::rename(&written, &at)?;
                return Ok(at);
            }
            _ => {}
        }
    }
    Err(failed)
}

/// What restores keep in the git directory `git`, by restore.
fn saved_in(git: &Path) -> io::Result<Vec<SavedRefs>> {
    let mut times = BTreeMap::<PathBuf, usize>::new();
    for name in names(git, &[])?.keys() {
        if let Ok(rest) = name.strip_prefix(REPLACED)
            && let Some(time) = rest.components().next()
        {
            *times.entry(Path::new(REPLACED).join(time)).or_default() += 1;
        }
    }
    Ok(times
        .into_iter()
        .map(|(under, refs)| SavedRefs {
            git_dir: git.to_owned(),
            under,
            refs,
        })
        .collect())
}
