//! Ids stored before a repository moved to the Reef backend (ADR 0128 decision 16).
//!
//! A read that **grants** (passing evidence, a sign-off, a carried approval) translates
//! through checked pairs (`git_map`) only, never a claim or the migrator's record:
//! [`translate`] and [`tree_names`]. One that **refuses, protects or shows** takes the
//! record too, through [`of`], whose answers say which is which
//! ([`reef_lib::jj::old_ids`]). Every lookup that only a migrated repository needs starts
//! at [`of`], so that one that was not migrated pays none.
//!
//! Also the mark a request carries to wherever its revisions are resolved, so that its
//! response can say one of them was a git id (`reef-resolved-from`). A repository thread and
//! the read pool take it by [`Mark`], a spawned task by [`spawn`].

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use reef_lib::jj::git_check::tree_git_ids;
use reef_lib::jj::old_ids::{OldIds, OldNames};
use reef_lib::jj::revset::{RESOLVED_FROM_GIT, RevisionError};
use reef_lib::jj::{BackendKind, ReadonlyRepo};
use tokio::task::JoinHandle;
use tonic::Status;

use crate::daemon::AppState;
use crate::error::status;
use crate::model::RepoId;
use crate::repo::RepoHandle;

/// [`reef_lib::jj::git_check::checked_commit`] or `checked_tree`.
pub(crate) type Checked =
    fn(&ReadonlyRepo, &str) -> Result<Option<String>, reef_lib::jj::BackendError>;

/// `repo`'s thread and its loaded repository, when it is on the Reef backend: no other holds
/// an id under an old name.
async fn reef(
    state: &AppState,
    repo: RepoId,
) -> Result<Option<(RepoHandle, Arc<ReadonlyRepo>)>, Status> {
    let handle = state.manager.handle(repo).map_err(status)?;
    if handle.backend_kind() != BackendKind::Reef {
        return Ok(None);
    }
    let head = state.reads.loaded(&handle).await.map_err(status)?;
    Ok(Some((handle, head)))
}

/// The translators made in this process: none for a repository that was never migrated.
static MADE: AtomicU64 = AtomicU64::new(0);

#[cfg(feature = "testing")]
pub(crate) fn translators_made() -> u64 {
    MADE.load(Ordering::Relaxed)
}

/// The translator of `repo`'s old ids, when it was migrated.
pub(crate) async fn of(state: &AppState, repo: RepoId) -> Result<Option<OldIds>, Status> {
    let Some((_, head)) = reef(state, repo).await? else {
        return Ok(None);
    };
    let found = OldIds::of(&head).map_err(failed)?;
    if found.is_some() {
        MADE.fetch_add(1, Ordering::Relaxed);
    }
    Ok(found)
}

/// A translation that could not be read.
pub(crate) fn failed(error: reef_lib::jj::BackendError) -> Status {
    status(RevisionError::Backend(error))
}

/// The git ids the Reef commit `commit` was converted from: none on a repository that was
/// not migrated.
pub(crate) async fn names_of_commit(
    state: &AppState,
    repo: RepoId,
    commit: &str,
) -> Result<OldNames, Status> {
    match of(state, repo).await? {
        Some(old) => old.names_of_commit(commit).map_err(failed),
        None => Ok(OldNames::default()),
    }
}

/// [`names_of_commit`] for a tree.
pub(crate) async fn names_of_tree(
    state: &AppState,
    repo: RepoId,
    tree: &str,
) -> Result<OldNames, Status> {
    match of(state, repo).await? {
        Some(old) => old.names_of_tree(tree).map_err(failed),
        None => Ok(OldNames::default()),
    }
}

/// `commit` and every git commit id it was known by, for a read that shows what was recorded
/// about it and grants nothing. A translation that cannot be read is logged.
pub(crate) fn commit_and_old_names(old: Option<&OldIds>, commit: &str) -> Vec<String> {
    let mut names = vec![commit.to_owned()];
    match old.map(|old| old.names_of_commit(commit)) {
        Some(Ok(found)) => names.extend(found.protecting().cloned()),
        Some(Err(error)) => {
            tracing::warn!(commit, error = %reef_lib::error::ErrorChain(&error), "cannot translate a commit's names");
        }
        None => {}
    }
    names
}

/// `tree` and every git tree id it was known by, for a read of jobs, which grants nothing. A
/// translation that cannot be read is logged, and the tree alone is read.
pub(crate) async fn tree_and_old_names(state: &AppState, repo: RepoId, tree: &str) -> Vec<String> {
    let mut names = vec![tree.to_owned()];
    match names_of_tree(state, repo, tree).await {
        Ok(old) => names.extend(old.protecting().cloned()),
        Err(error) => tracing::warn!(%repo, tree, %error, "cannot translate a tree's names"),
    }
    names
}

/// The git tree ids that evidence keyed `gitTree` may name the Reef tree `tree` of `repo` by.
pub(crate) async fn tree_names(
    state: &AppState,
    repo: RepoId,
    tree: &str,
) -> Result<Vec<String>, Status> {
    let Some((handle, head)) = reef(state, repo).await? else {
        return Ok(Vec::new());
    };
    let named = state.db.git_tree_ids(repo).map_err(status)?;
    if named.is_empty() {
        return Ok(Vec::new());
    }
    let tree = tree.to_owned();
    state
        .reads
        .run(&handle, move || async move {
            tree_git_ids(&head, &tree, &named).await
        })
        .await
        .map_err(status)?
        .map_err(|error| status(RevisionError::Backend(error)))
}

/// Replaces each of `ids` that `checked` pairs with a Reef id by that id. The rest, ids of
/// this repository among them, stay as they are.
pub(crate) async fn translate(
    state: &AppState,
    repo: RepoId,
    checked: Checked,
    ids: Vec<&mut String>,
) -> Result<(), Status> {
    if ids.is_empty() {
        return Ok(());
    }
    let Some((handle, head)) = reef(state, repo).await? else {
        return Ok(());
    };
    let old: Vec<String> = ids.iter().map(|id| (**id).clone()).collect();
    let new = state
        .reads
        .run(&handle, move || async move {
            old.iter()
                .map(|id| checked(&head, id))
                .collect::<Result<Vec<_>, _>>()
        })
        .await
        .map_err(status)?
        .map_err(|error| status(RevisionError::Backend(error)))?;
    for (id, new) in ids.into_iter().zip(new) {
        if let Some(new) = new {
            *id = new;
        }
    }
    Ok(())
}

/// The calling request's mark, to take to another thread.
pub(crate) struct Mark(Option<Arc<AtomicBool>>);

impl Mark {
    pub(crate) fn current() -> Self {
        Self(RESOLVED_FROM_GIT.try_with(Arc::clone).ok())
    }

    /// Runs `work` on this thread for the request the mark is of.
    pub(crate) fn run<T>(self, work: impl FnOnce() -> T) -> T {
        match self.0 {
            Some(mark) => RESOLVED_FROM_GIT.sync_scope(mark, work),
            None => work(),
        }
    }
}

/// `tokio::spawn`, taking the calling request's mark to the new task. A module that resolves
/// revisions spawns through this and nothing else.
pub(crate) fn spawn<F>(work: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    match RESOLVED_FROM_GIT.try_with(Arc::clone) {
        Ok(mark) => tokio::spawn(RESOLVED_FROM_GIT.scope(mark, work)),
        Err(_) => tokio::spawn(work),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code")]

    use std::path::{Path, PathBuf};

    fn sources(at: &Path, found: &mut Vec<PathBuf>) {
        if at.is_dir() {
            for entry in std::fs::read_dir(at).unwrap() {
                sources(&entry.unwrap().path(), found);
            }
        } else {
            found.push(at.to_owned());
        }
    }

    /// A task has its request's mark only through [`super::spawn`], so a module that resolves
    /// revisions must not call tokio's: the response would not say an id was old.
    ///
    /// It reads for `tokio::spawn(` and `task::spawn(` in modules whose text calls
    /// `resolve_revision(`. It does not see `JoinSet::spawn`, `Handle::spawn`, a turbofish, an
    /// imported alias, or a module that resolves only through another. The writes themselves
    /// are held by `mark::every_write_says_the_id_was_old`.
    #[test]
    fn modules_that_resolve_spawn_through_here() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut resolving = 0;
        let mut bare = Vec::new();
        for module in std::fs::read_dir(src).unwrap() {
            let mut files = Vec::new();
            sources(&module.unwrap().path(), &mut files);
            let files: Vec<(PathBuf, String)> = files
                .into_iter()
                .map(|file| (file.clone(), std::fs::read_to_string(file).unwrap()))
                .collect();
            if !files
                .iter()
                .any(|(_, text)| text.contains("resolve_revision("))
            {
                continue;
            }
            resolving += 1;
            for (file, text) in files {
                if file.ends_with("old_ids.rs") {
                    continue;
                }
                for (line, code) in text.lines().enumerate() {
                    if code.contains("tokio::spawn(") || code.contains("task::spawn(") {
                        bare.push(format!("{}:{}", file.display(), line + 1));
                    }
                }
            }
        }
        assert!(resolving > 3, "the modules were not found");
        assert!(bare.is_empty(), "use crate::old_ids::spawn at {bare:#?}");
    }
}
