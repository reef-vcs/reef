//! What a restore does to a colocated repository's `.git` and to the submodules' git
//! directories in it (ADR 0020): no damaged file of the backup stands where a good one could.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use reef_client::build::shell_quote;

use super::Staging;
use crate::maintenance::backup::{Bad, Existing, Named, intact, named_by_content, walk_copy};

/// What restoring a `.git` found, for the report.
#[derive(Default)]
pub(super) struct GitRestored {
    /// Damaged files of the backup, where the repository's own were kept.
    pub damaged: Vec<PathBuf>,
    /// Damaged files of the backup not restored, though the repository has none of the name.
    pub not_restored: Vec<PathBuf>,
    pub warnings: Vec<String>,
}

impl GitRestored {
    /// Adds what restoring another repository's `.git` found.
    pub(super) fn add(&mut self, other: GitRestored) {
        self.damaged.extend(other.damaged);
        self.not_restored.extend(other.not_restored);
        self.warnings.extend(other.warnings);
    }
}

/// A colocated repository's `.git` from `held`, its backup directory: created whole if
/// missing (without git's index, which jj's next colocated command writes); otherwise the
/// copy's objects added (none removed) and everything else of the copy (loose refs,
/// `packed-refs`, `HEAD`, `config`) written over, except the links in `kept`. Loose refs the
/// copy lacks are left alone; a ref only in the live `packed-refs` is replaced with the
/// copy's file. Without a `stamp`, nothing is changed.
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
    let apart: Vec<&Path> = apart.iter().map(PathBuf::as_path).collect();
    walk_copy(&from, into, &[], &apart, Existing::Replace, write)?;
    if !write {
        return Ok(done);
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
