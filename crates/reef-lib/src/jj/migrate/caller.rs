//! What a caller of [`super::migrate`] does around a run: keep other runs out and the user's
//! working copies still, remove a staging directory, and read what the source holds that a
//! run does not convert. Nothing here writes to the repository but jj's working-copy lock
//! files, which go with their locks.

use std::collections::{BTreeSet, HashSet};
use std::fs::{File, TryLockError};
use std::path::Path;
use std::time::Instant;

use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_heads_store::OpHeadsStore as _;
use jj_lib::op_store::{OpStore as _, RootOperationData, View};
use jj_lib::ref_name::{GitRefName, WorkspaceName};
use jj_lib::simple_op_heads_store::SimpleOpHeadsStore;
use jj_lib::simple_op_store::SimpleOpStore;

use super::plan::{is_reefs_own, workspaces};
use super::source::Layout;
use super::{MigrateError, Result, io_at, jj_command, staging};
use crate::jj::gc::{CHECKOUT_LOCK_WAIT, lock_checkout};

/// Holds a repository for one run: while it lasts no other run can take it, in this process
/// or another. The lock is on the `.jj` directory itself, so it leaves no file, goes with
/// the process, and is one lock for every path that reaches that directory.
#[derive(Debug)]
pub struct MigrationLock {
    _jj: File,
}

/// Takes the [`MigrationLock`] of the repository whose main workspace is at `workspace_root`.
///
/// # Errors
///
/// [`MigrateError::InProgress`] while another run holds it, or `.jj` cannot be opened.
pub fn lock(workspace_root: &Path) -> Result<MigrationLock> {
    let path = workspace_root.join(".jj");
    let jj = File::open(&path).map_err(io_at(&path))?;
    match jj.try_lock() {
        Ok(()) => Ok(MigrationLock { _jj: jj }),
        Err(TryLockError::WouldBlock) => Err(MigrateError::InProgress { path }),
        Err(TryLockError::Error(source)) => Err(MigrateError::Io { path, source }),
    }
}

/// Removes the staging directory of the repository whose main workspace is at
/// `workspace_root`, if there is one: what a run that succeeded or was killed left. The
/// caller holds the [`MigrationLock`].
///
/// # Errors
///
/// As [`super::migrate`] before it converts anything: the repository is not one it reads,
/// or the directory cannot or must not be removed.
pub fn discard(workspace_root: &Path) -> Result<()> {
    Layout::read(workspace_root)?;
    staging::remove(workspace_root)
}

/// What the source holds that a caller reports or refuses.
#[derive(Debug, Default)]
pub struct Survey {
    /// The git repository's remotes.
    pub git_remotes: Vec<String>,
    /// Git refs, by full name, and `HEAD`, that jj has not imported as they are now.
    pub unimported_refs: Vec<String>,
    /// The jj workspaces named as Reef's own that a head view names.
    pub reef_workspaces: Vec<String>,
}

/// jj's working-copy locks of the user's workspaces, which `jj` commands that snapshot or
/// check out wait for.
pub struct WorkingCopies {
    _locks: Vec<jj_lib::lock::FileLock>,
}

/// Locks the working copy of every workspace of the user's that a head view names, so that
/// none changes under a run, and reads what else the caller reports. A workspace with no
/// directory or no working copy is not locked: the run refuses it.
///
/// # Errors
///
/// [`MigrateError::Busy`] when a `jj` command holds one for [`CHECKOUT_LOCK_WAIT`], or the
/// repository cannot be read.
pub async fn hold(workspace_root: &Path) -> Result<(Survey, WorkingCopies)> {
    let layout = Layout::read(workspace_root)?;
    let root_data = RootOperationData {
        root_commit_id: CommitId::from_bytes(
            gix::ObjectId::null(layout.git.object_hash()).as_bytes(),
        ),
    };
    let op_store = SimpleOpStore::load(&layout.repo_path.join("op_store"), root_data);
    let heads = SimpleOpHeadsStore::load(&layout.repo_path.join("op_heads"))
        .get_op_heads()
        .await?;
    let mut views = Vec::with_capacity(heads.len());
    for head in &heads {
        let operation = op_store.read_operation(head).await?;
        views.push(op_store.read_view(&operation.view_id).await?);
    }
    let (reefs, users): (BTreeSet<_>, BTreeSet<_>) = views
        .iter()
        .flat_map(|view| view.wc_commit_ids.keys().cloned())
        .partition(|name| is_reefs_own(name.as_str()));

    let jj = jj_command(workspace_root);
    let deadline = Instant::now() + CHECKOUT_LOCK_WAIT;
    let mut locks = Vec::new();
    for (name, path) in workspaces(&layout.repo_path, &jj, workspace_root, users)? {
        let state = path.join(".jj/working_copy");
        if !state.join("checkout").is_file() {
            continue;
        }
        let lock =
            lock_checkout(&state, deadline).map_err(|error| MigrateError::Load(Box::new(error)))?;
        locks.push(lock.ok_or_else(|| MigrateError::Busy {
            name: name.as_str().to_owned(),
            path: path.clone(),
        })?);
    }

    let survey = Survey {
        git_remotes: layout
            .git
            .remote_names()
            .iter()
            .map(ToString::to_string)
            .collect(),
        unimported_refs: unimported_refs(&layout.git, &views, workspace_root)?,
        reef_workspaces: reefs.iter().map(|name| name.as_str().to_owned()).collect(),
    };
    Ok((survey, WorkingCopies { _locks: locks }))
}

/// The git refs that an import would change `views` for, as jj finds them: a branch, tag or
/// remote-tracking branch that names a commit no view records for it, one a view records and
/// git no longer has, and the `HEAD` of a colocated repository.
fn unimported_refs(
    git: &gix::Repository,
    views: &[View],
    workspace_root: &Path,
) -> Result<Vec<String>> {
    let records = |name: &str, id: &gix::oid| {
        views.iter().any(|view| {
            view.git_refs
                .get(GitRefName::new(name))
                .is_some_and(|target| {
                    target
                        .adds()
                        .flatten()
                        .any(|commit| commit.as_bytes() == id.as_bytes())
                })
        })
    };
    let mut found = BTreeSet::new();
    let mut seen = HashSet::new();
    let references = git.references().map_err(MigrateError::git)?;
    for reference in references.all().map_err(MigrateError::git)? {
        let reference = reference.map_err(MigrateError::git)?;
        let Ok(name) = std::str::from_utf8(reference.name().as_bstr()) else {
            continue;
        };
        // What jj imports: not its own refs, a remote's symbolic `HEAD`, or the remote
        // name it keeps for itself.
        let imported = ["refs/heads/", "refs/tags/", "refs/remotes/"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
            && !name.starts_with("refs/remotes/git/")
            && reference.target().try_id().is_some();
        if !imported {
            continue;
        }
        let name = name.to_owned();
        seen.insert(name.clone());
        // A ref to a missing object, a tree or a blob is one jj leaves alone.
        let Ok(id) = reference.into_fully_peeled_id() else {
            continue;
        };
        let commit = git
            .try_find_header(id.detach())
            .ok()
            .flatten()
            .is_some_and(|header| header.kind() == gix::objs::Kind::Commit);
        if commit && !records(&name, &id.detach()) {
            found.insert(name);
        }
    }
    for view in views {
        for name in view.git_refs.keys() {
            if !seen.contains(name.as_str()) {
                found.insert(name.as_str().to_owned());
            }
        }
    }
    let colocated = workspace_root
        .join(".git")
        .canonicalize()
        .is_ok_and(|dot_git| dot_git == git.git_dir());
    if colocated && let Ok(head) = git.head_id() {
        let checkout = workspace_root.join(".jj/working_copy/checkout");
        let here = super::plan::checked_out(&checkout)?;
        let here: &WorkspaceName = &here;
        let recorded = views.iter().any(|view| {
            view.git_heads.get(here).is_some_and(|target| {
                target
                    .adds()
                    .flatten()
                    .any(|commit| commit.as_bytes() == head.as_bytes())
            })
        });
        if !recorded {
            found.insert("HEAD".to_owned());
        }
    }
    Ok(found.into_iter().collect())
}

/// Why a run refuses a repository, for a caller that lists what stands in the way.
#[derive(Debug, PartialEq, Eq)]
pub struct Refusal {
    /// A stable code.
    pub reason: &'static str,
    /// The command in the error's message that is the next step, where one is safe to run
    /// as it is.
    pub next: Option<String>,
}

impl MigrateError {
    /// `None` when the run failed rather than refused.
    pub fn refusal(&self) -> Option<Refusal> {
        let (reason, next) = match self {
            Self::Unsupported { .. } => ("MIGRATION_SOURCE_UNSUPPORTED", None),
            Self::Shallow { git } => (
                "MIGRATION_SOURCE_SHALLOW",
                Some(format!("{git} fetch --unshallow")),
            ),
            Self::Replaced { id, git } => (
                "MIGRATION_SOURCE_REPLACED",
                Some(format!("{git} replace -d {id}")),
            ),
            // The remedy's `git` command fetches; its `jj` one drops history.
            Self::Missing { remedy, .. } => (
                "MIGRATION_SOURCE_INCOMPLETE",
                remedy
                    .split('`')
                    .skip(1)
                    .step_by(2)
                    .find(|command| command.starts_with("git "))
                    .map(ToOwned::to_owned),
            ),
            Self::Corrupt { git, .. } => ("MIGRATION_SOURCE_CORRUPT", Some(format!("{git} fsck"))),
            Self::Unrepresentable { .. } => ("MIGRATION_SOURCE_UNREPRESENTABLE", None),
            Self::Workspace { .. } => ("WORKSPACE_UNREADABLE", None),
            Self::Busy { .. } => ("WORKSPACE_BUSY", None),
            Self::LowDiskSpace { .. } => ("LOW_DISK_SPACE", None),
            Self::Leftover { run: None, .. } => ("STAGING_LEFTOVER", None),
            _ => return None,
        };
        Some(Refusal { reason, next })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_run_is_kept_out_until_the_first_ends() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(root.join(".jj")).unwrap();
        let linked = dir.path().join("linked");
        std::fs::create_dir(&linked).unwrap();
        std::os::unix::fs::symlink(root.join(".jj"), linked.join(".jj")).unwrap();

        let held = lock(&root).unwrap();
        for other in [&root, &linked] {
            assert!(matches!(lock(other), Err(MigrateError::InProgress { .. })));
        }
        drop(held);
        lock(&linked).unwrap();
        assert_eq!(std::fs::read_dir(root.join(".jj")).unwrap().count(), 0);
    }
}
