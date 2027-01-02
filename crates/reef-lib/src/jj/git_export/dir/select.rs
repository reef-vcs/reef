//! What an export takes when nobody says more, and where the repository was migrated from.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use futures::TryStreamExt as _;
use jj_lib::backend::CommitId;
use jj_lib::git::REMOTE_NAME_FOR_LOCAL_GIT_REPO;
use jj_lib::git_backend::GitBackend;
use jj_lib::ref_name::RefName;
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use jj_lib::revset::ResolvedRevsetExpression;

use super::{ExportDirError, Result, backend, io_at, open_git};
use crate::jj::RemoteConfig;
use crate::jj::git_check::gix_hash;
use crate::jj::git_export::Exporter;
use crate::jj::migrate::quoted;
use crate::jj::push::remote_names;
use crate::jj::revset::{DEFAULT_REMOTE, Destinations, trunk};

/// The branches of an export, and what is history already.
#[derive(Debug, Default)]
pub struct Selection {
    /// Each branch by its git name and the commit it is at, the default one first: what
    /// [`ExportRequest::branches`](super::ExportRequest::branches) takes.
    pub branches: Vec<(String, CommitId)>,
    /// The commits of `trunk()`, of every landing destination and of every git remote's
    /// branches and tags: what [`ExportRequest::history`](super::ExportRequest::history)
    /// takes.
    pub history: Vec<CommitId>,
}

/// The branches an export of `repo` takes: `trunk()`'s bookmark, every landing destination
/// of `destinations`, every bookmark whose commit is on a git remote, and each of `named`.
/// Nothing else leaves, so that no draft does unasked.
///
/// `root` is the main workspace's root. The remote of its store is not a git remote: what is
/// only there may be a draft.
///
/// # Errors
///
/// [`ExportDirError::NoBookmark`] and [`ExportDirError::ConflictedBookmark`] for a name of
/// `named`, [`ExportDirError::NoCommit`] when there is no branch at all, and a repository
/// that cannot be read.
pub async fn select_branches(
    repo: &ReadonlyRepo,
    root: &Path,
    destinations: &Destinations,
    named: &[String],
) -> Result<Selection> {
    let view = repo.view();
    let store_remote = store_remote(root)?;
    let mut on_remotes = Vec::new();
    for (symbol, reference) in view.all_remote_bookmarks().chain(view.all_remote_tags()) {
        let remote = symbol.remote.as_str();
        if symbol.remote != REMOTE_NAME_FOR_LOCAL_GIT_REPO
            && store_remote.as_deref() != Some(remote)
        {
            on_remotes.extend(reference.target.adds().flatten().cloned());
        }
    }

    let mut selection = Selection::default();
    let mut taken = HashSet::new();
    let mut take = |selection: &mut Selection, name: &str, commit: CommitId| {
        if taken.insert(name.to_owned()) {
            selection.branches.push((name.to_owned(), commit));
        }
    };
    if let Some(trunk) = trunk(repo) {
        let commit = trunk.commit_id.to_id();
        selection.history.push(commit.clone());
        take(&mut selection, branch_of(&trunk.bookmark), commit);
    }
    for name in destinations.names() {
        if let Some(commit) = view.get_local_bookmark(RefName::new(name)).as_normal() {
            selection.history.push(commit.clone());
            take(&mut selection, name, commit.clone());
        }
    }

    let local: BTreeMap<&str, &CommitId> = view
        .local_bookmarks()
        .filter_map(|(name, target)| Some((name.as_str(), target.as_normal()?)))
        .collect();
    let heads = local.values().map(|&commit| commit.clone()).collect();
    let pushed = ResolvedRevsetExpression::commits(heads)
        .intersection(&ResolvedRevsetExpression::commits(on_remotes.clone()).ancestors());
    let pushed: HashSet<CommitId> = pushed
        .evaluate(repo)
        .map_err(backend)?
        .stream()
        .try_collect()
        .await
        .map_err(backend)?;
    for (name, commit) in &local {
        if pushed.contains(*commit) && *commit != repo.store().root_commit_id() {
            take(&mut selection, name, (*commit).clone());
        }
    }
    selection.history.extend(on_remotes);

    for name in named {
        let target = view.get_local_bookmark(RefName::new(name));
        if target.is_absent() {
            return Err(ExportDirError::NoBookmark(name.clone()));
        }
        let Some(commit) = target.as_normal() else {
            return Err(ExportDirError::ConflictedBookmark(name.clone()));
        };
        take(&mut selection, name, commit.clone());
    }
    if selection.branches.is_empty() {
        return Err(ExportDirError::NoCommit(None));
    }
    Ok(selection)
}

/// The `git push` of the default branch and of each landing destination of `repo`, which is
/// git-backed and so needs no export: each command as a shell reads it. `None` for a
/// Reef-backend repository.
pub fn git_pushes(repo: &ReadonlyRepo, destinations: &Destinations) -> Option<Vec<String>> {
    let backend = repo.store().backend_impl::<GitBackend>()?;
    let git_dir = backend.git_repo_path().canonicalize();
    let git_dir = git_dir.unwrap_or_else(|_| backend.git_repo_path().to_owned());
    let remotes = remote_names(repo).unwrap_or_default();
    let remote = remotes
        .iter()
        .find(|name| *name == DEFAULT_REMOTE)
        .or_else(|| remotes.first())
        .map_or_else(|| "<remote>".to_owned(), |name| quoted(name).into_owned());
    let trunk = trunk(repo).map(|trunk| branch_of(&trunk.bookmark).to_owned());
    let mut branches: Vec<&str> = trunk.as_deref().into_iter().collect();
    for name in destinations.names() {
        if !branches.contains(&name.as_str()) {
            branches.push(name);
        }
    }
    if branches.is_empty() {
        branches.push("<branch>");
    }
    let git = format!("git --git-dir={}", quoted(&git_dir.to_string_lossy()));
    Some(
        branches
            .into_iter()
            .map(|branch| {
                let branch = if branch.starts_with('<') {
                    branch.into()
                } else {
                    quoted(branch)
                };
                format!("{git} push {remote} {branch}")
            })
            .collect(),
    )
}

/// The branch a name of [`trunk`] is of: `main` for `main@origin`.
fn branch_of(bookmark: &str) -> &str {
    bookmark.split_once('@').map_or(bookmark, |(name, _)| name)
}

/// The name of the store remote `.jj/repo/store/reef/remote.toml` records, if it has one.
fn store_remote(root: &Path) -> Result<Option<String>> {
    let path = root.join(".jj/repo/store/reef/remote.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_at(&path)(error)),
    };
    let config: RemoteConfig = toml::from_str(&text)
        .map_err(|error| io_at(&path)(std::io::Error::other(error.to_string())))?;
    Ok(Some(config.name))
}

/// The git repository the repository at `root` was migrated from, when this machine has it:
/// the one the kept git backend names, the one `--finish` keeps for a repository that was
/// not colocated, or a colocated `.git`. One of the other git hash is some other repository.
pub fn find_originals(repo: &ReadonlyRepo, root: &Path) -> Option<PathBuf> {
    let hash = gix_hash(Exporter::new(repo)?.hash);
    let kept = root.join(".jj/repo.git-backend/store");
    let named = std::fs::read_to_string(kept.join("git_target"))
        .ok()
        .map(|target| kept.join(target));
    let candidates = [
        named,
        Some(root.join(".jj/git-kept")),
        Some(root.join(".git")),
    ];
    let found = candidates.into_iter().flatten().find(|path| {
        // One that does not open is taken, so that the export says so.
        path.exists() && open_git(path).map_or(true, |git| git.object_hash() == hash)
    })?;
    Some(found.canonicalize().unwrap_or(found))
}
