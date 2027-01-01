//! What git holds for the repository, set beside what jj's view records: the refs, and the
//! `HEAD` of every jj workspace and git worktree. A run converts what jj's view has, so what
//! only git holds stays behind. Nothing here writes.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::{RefTarget, View};
use jj_lib::ref_name::{GitRefName, WorkspaceNameBuf};

use super::caller::Heads;
use super::plan::checked_out;
use super::source::Layout;
use super::{MigrateError, Migrated, Result, git_command, io_at};
use crate::jj::git_tip::{Tip, tip};
use crate::jj::repo::CommitIdHex;

/// The files in a worktree's git directory that hold commits and are no ref: what an
/// operation in progress, or the last one, left.
const PSEUDO_REFS: [&str; 7] = [
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "REBASE_HEAD",
    "BISECT_HEAD",
    "ORIG_HEAD",
    "FETCH_HEAD",
];

/// The refs each worktree has for itself, which a walk of the repository's refs sees for one
/// worktree only.
const WORKTREE_REFS: [&str; 3] = ["refs/worktree/", "refs/bisect/", "refs/rewritten/"];

/// What the source holds that a caller reports or refuses.
#[derive(Debug, Default)]
pub struct Survey {
    /// The git repository's remotes.
    pub git_remotes: Vec<String>,
    /// What `jj git import` in the main workspace would take in: refs, by full name, as jj
    /// finds them changed, and `HEAD` for the main workspace's own.
    pub unimported_refs: Vec<String>,
    /// The other jj workspaces whose `HEAD` jj has not imported, with their directories.
    pub unimported_heads: Vec<(String, PathBuf)>,
    /// The refs jj imports, and detached `HEAD`s, whose commit git cannot read.
    pub unreadable: Vec<Unreadable>,
    /// The jj workspaces named as Reef's own that a head view names.
    pub reef_workspaces: Vec<String>,
    /// The detached `HEAD`s of git worktrees that are no jj workspace.
    worktree_heads: Vec<(PathBuf, gix::ObjectId)>,
    /// What jj never imports, with the commit it holds, if it holds one.
    never_imported: Vec<(String, Option<gix::ObjectId>)>,
    /// `git` naming the repository.
    git: String,
}

/// Something git holds and cannot read: what it reaches cannot be checked.
#[derive(Debug, PartialEq, Eq)]
pub struct Unreadable {
    /// The ref, or the `HEAD` and where it is.
    pub name: String,
    /// The object that does not read.
    pub id: String,
    /// It is not in the repository, rather than there and damaged.
    pub missing: bool,
}

/// A git worktree, no jj workspace, whose detached `HEAD` a run does not convert.
#[derive(Debug, PartialEq, Eq)]
pub struct UnheldHead {
    /// The worktree's directory.
    pub worktree: PathBuf,
    /// The commit.
    pub commit: CommitIdHex,
    /// The command that makes a branch of it, which jj then imports.
    pub keep: String,
}

impl Survey {
    /// The command that names what does not read.
    pub fn fsck(&self) -> String {
        format!("{} fsck", self.git)
    }

    fn unreadable(&mut self, name: String, id: gix::ObjectId, missing: bool) {
        self.unreadable.push(Unreadable {
            name,
            id: id.to_string(),
            missing,
        });
    }

    /// The git worktrees whose detached `HEAD` `migrated` does not hold.
    pub fn unheld_heads(&self, migrated: &Migrated) -> Vec<UnheldHead> {
        self.worktree_heads
            .iter()
            .filter(|(_, commit)| !migrated.commits.contains(commit))
            .map(|(worktree, commit)| {
                let id = CommitIdHex::of(&CommitId::from_bytes(commit.as_bytes()));
                let hex = commit.to_string();
                UnheldHead {
                    worktree: worktree.clone(),
                    keep: format!("{} branch reef-kept-{hex:.12} {hex}", self.git),
                    commit: id,
                }
            })
            .collect()
    }

    /// What jj never imports and `migrated` does not hold either, by name: it is in git and
    /// nowhere else.
    pub fn left_in_git(&self, migrated: &Migrated) -> Vec<String> {
        self.never_imported
            .iter()
            .filter(|(_, commit)| commit.is_none_or(|commit| !migrated.commits.contains(&commit)))
            .map(|(name, _)| name.clone())
            .collect()
    }
}

/// Reads what the repository whose main workspace is at `workspace_root` holds. Take it
/// under [`super::hold`]'s locks for one state of the workspaces.
///
/// # Errors
///
/// The repository cannot be read, or a workspace cannot be found ([`MigrateError`]).
pub async fn survey(workspace_root: &Path) -> Result<Survey> {
    let layout = Layout::read(workspace_root)?;
    let heads = Heads::read(&layout, workspace_root).await?;
    let git = &layout.git;
    let mut survey = Survey {
        git_remotes: git.remote_names().iter().map(ToString::to_string).collect(),
        reef_workspaces: heads.reefs,
        git: git_command(git.common_dir()),
        ..Survey::default()
    };
    let tips = survey.refs(git, &heads.views)?;
    let claimed = survey.workspace_heads(git, &heads.views, &heads.users, workspace_root)?;
    survey.worktrees(git, &claimed, &tips)?;
    Ok(survey)
}

impl Survey {
    /// Sorts git's refs into what an import would change and what jj never imports.
    /// Returns the commits that the refs jj imports point at.
    fn refs(&mut self, git: &gix::Repository, views: &[View]) -> Result<HashSet<gix::ObjectId>> {
        let mut tips = HashSet::new();
        let mut found = BTreeSet::new();
        let mut seen = HashSet::new();
        let references = git.references().map_err(MigrateError::git)?;
        for reference in references.all().map_err(MigrateError::git)? {
            let reference = reference.map_err(MigrateError::git)?;
            let bytes = reference.name().as_bstr().to_owned();
            // jj's own, and notes, which are listed as what stays in git.
            if bytes.starts_with(b"refs/jj/") || bytes.starts_with(b"refs/notes/") {
                continue;
            }
            // jj's own rule for the names it imports.
            let imported = std::str::from_utf8(&bytes)
                .ok()
                .filter(|name| jj_lib::git::parse_git_ref(GitRefName::new(name)).is_some());
            // A symbolic ref jj does not import, as a remote's `HEAD`, holds nothing itself.
            if imported.is_none() && reference.target().try_id().is_none() {
                continue;
            }
            // jj follows symbolic branches.
            let held = tip(git, &reference.inner.target);
            match (imported, held) {
                // A ref to a missing object, a tree or a blob is one jj takes as absent.
                (Some(name), Tip::Commit(id)) => {
                    seen.insert(name.to_owned());
                    tips.insert(id);
                    if !records(views, |view| view.git_refs.get(GitRefName::new(name)), &id) {
                        found.insert(name.to_owned());
                    }
                }
                (Some(name), Tip::Unreadable { id, missing }) => {
                    seen.insert(name.to_owned());
                    self.unreadable(name.to_owned(), id, missing);
                }
                (_, Tip::Commit(id)) => self.never_imported.push((bytes.to_string(), Some(id))),
                _ => self.never_imported.push((bytes.to_string(), None)),
            }
        }
        for view in views {
            for name in view.git_refs.keys() {
                if !seen.contains(name.as_str()) {
                    found.insert(name.as_str().to_owned());
                }
            }
        }
        self.unimported_refs = found.into_iter().collect();
        Ok(tips)
    }

    /// The `HEAD` of each jj workspace whose directory is a worktree of the repository,
    /// as jj imports it there. Returns those worktrees' git directories.
    fn workspace_heads(
        &mut self,
        git: &gix::Repository,
        views: &[View],
        users: &[(WorkspaceNameBuf, PathBuf)],
        workspace_root: &Path,
    ) -> Result<HashSet<PathBuf>> {
        let common = canonical(git.common_dir())?;
        let main = checked_out(&workspace_root.join(".jj/working_copy/checkout"))?;
        let mut claimed = HashSet::new();
        for (name, path) in users {
            let Ok(here) = gix::open(path) else {
                continue;
            };
            if !here
                .common_dir()
                .canonicalize()
                .is_ok_and(|dir| dir == common)
            {
                continue;
            }
            claimed.insert(canonical(here.git_dir())?);
            let Ok(Some(head)) = here.try_find_reference("HEAD") else {
                continue;
            };
            let id = match tip(&here, &head.inner.target) {
                Tip::Commit(id) => id,
                // A branch `HEAD` is on is listed as that branch.
                Tip::Unreadable { id, missing } if head.target().try_id().is_some() => {
                    let at = if *name == main {
                        "HEAD".to_owned()
                    } else {
                        format!("HEAD in jj workspace {}", name.as_str())
                    };
                    self.unreadable(at, id, missing);
                    continue;
                }
                _ => continue,
            };
            if records(views, |view| view.git_heads.get(name), &id) {
                continue;
            }
            if *name == main {
                self.unimported_refs.push("HEAD".to_owned());
                self.unimported_refs.sort();
            } else {
                self.unimported_heads
                    .push((name.as_str().to_owned(), path.clone()));
            }
        }
        Ok(claimed)
    }

    /// The other git worktrees' detached `HEAD`s, and what every worktree holds for itself.
    /// A `HEAD` at one of `tips` is converted once its ref is imported, which is reported
    /// for the ref.
    fn worktrees(
        &mut self,
        git: &gix::Repository,
        claimed: &HashSet<PathBuf>,
        tips: &HashSet<gix::ObjectId>,
    ) -> Result<()> {
        let trees = git.worktrees_including_main().map_err(MigrateError::git)?;
        for (index, tree) in trees.enumerate() {
            let tree = tree.map_err(MigrateError::git)?;
            let dir = tree.git_dir().to_owned();
            let at = tree.workdir().unwrap_or(&dir).to_owned();
            // The main worktree comes first, and its own refs are among the repository's.
            let of = if index == 0 {
                String::new()
            } else {
                format!(" of git worktree {}", at.display())
            };
            if !claimed.contains(&canonical(&dir)?)
                && let Ok(head) = tree.head()
                && head.is_detached()
                && let Some(id) = head.id()
                && !tips.contains(&id.detach())
            {
                match tip(&tree, &gix::refs::Target::Object(id.detach())) {
                    Tip::Unreadable { id, missing } => {
                        let at = format!("HEAD of git worktree {}", at.display());
                        self.unreadable(at, id, missing);
                    }
                    _ => self.worktree_heads.push((at.clone(), id.detach())),
                }
            }
            for name in PSEUDO_REFS {
                let path = dir.join(name);
                // Bytes: `FETCH_HEAD` spells branch names as git has them.
                let held = match std::fs::read(&path) {
                    Ok(held) => held,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(io_at(&path)(error)),
                };
                // `FETCH_HEAD` names a commit on each of its lines.
                let commits = held
                    .split(|byte| *byte == b'\n')
                    .filter_map(|line| line.split(u8::is_ascii_whitespace).next())
                    .filter_map(|hex| gix::ObjectId::from_hex(hex).ok());
                for commit in commits {
                    self.never_imported
                        .push((format!("{name}{of}"), Some(commit)));
                }
            }
            if index == 0 {
                continue;
            }
            let references = tree.references().map_err(MigrateError::git)?;
            for prefix in WORKTREE_REFS {
                for reference in references.prefixed(prefix).map_err(MigrateError::git)? {
                    let reference = reference.map_err(MigrateError::git)?;
                    let name = reference.name().as_bstr().to_string();
                    let commit = reference.into_fully_peeled_id().ok().map(gix::Id::detach);
                    self.never_imported.push((format!("{name}{of}"), commit));
                }
            }
        }
        self.never_imported.sort();
        self.never_imported.dedup();
        Ok(())
    }
}

fn canonical(path: &Path) -> Result<PathBuf> {
    path.canonicalize().map_err(io_at(path))
}

/// Whether one of `views` records `id` at the target `at` picks of it.
fn records<'a>(
    views: &'a [View],
    at: impl Fn(&'a View) -> Option<&'a RefTarget>,
    id: &gix::oid,
) -> bool {
    views.iter().filter_map(at).any(|target| {
        target
            .adds()
            .flatten()
            .any(|commit| commit.as_bytes() == id.as_bytes())
    })
}
