//! Ids stored before a repository moved to the Reef backend (ADR 0128 decision 16), as the
//! reads that **grant** take them: passing evidence, a sign-off, a carried approval. They
//! translate through checked pairs (`git_map`) only, never a claim or the migrator's record.
//!
//! Also the mark a request carries to the threads that resolve its revisions, so that its
//! response can say one of them was a git id (`reef-resolved-from`).

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use reef_lib::jj::git_check::tree_git_ids;
use reef_lib::jj::revset::{RESOLVED_FROM_GIT, RevisionError};
use reef_lib::jj::{BackendKind, ReadonlyRepo};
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

/// The git tree ids that evidence keyed `gitTree` may name the Reef tree `tree` of `repo` by.
pub(crate) async fn tree_names(
    state: &AppState,
    repo: RepoId,
    tree: &str,
) -> Result<Vec<String>, Status> {
    let Some((handle, head)) = reef(state, repo).await? else {
        return Ok(Vec::new());
    };
    let tree = tree.to_owned();
    state
        .reads
        .run(
            &handle,
            move || async move { tree_git_ids(&head, &tree).await },
        )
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
