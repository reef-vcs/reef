//! A write acts on the commit that holds a workspace's files, or refuses
//! (#382, #569).
//!
//! A workspace's row names the commit its last snapshot left it on, and its
//! files are that commit's. The view can put the workspace on another
//! commit before its next snapshot: Reef's import of git refs, a `jj`
//! command at the root, or another request's write moved it. The next
//! snapshot checks that commit out when it has the row's commit's tree or
//! the move was a decision about the row's commit, and otherwise diverges
//! and keeps the files in a new commit
//! ([`reef_lib::jj::snapshot::holds_snapshot`]). Until it runs, a write on
//! the view's commit after a move of the second kind would act on a commit
//! without the workspace's files.

use std::sync::{Arc, Mutex, PoisonError};

use reef_lib::error::ErrorChain;
use reef_lib::jj::rewrite::RewriteError;
use reef_lib::jj::snapshot::CameFrom;
use reef_lib::jj::{CommitIdHex, OpMeta, ReadonlyRepo};

use super::create::refresh_for_resolve;
use super::{Manager, ManagerError, WorkspaceEntry};
use crate::model::{RepoId, WorkspaceState};
use crate::repo::RepoHead;

/// What the last write's check of a workspace found about the view moving
/// it off its row's commit, so the next check reads only the operations
/// since (#582).
#[derive(Default)]
pub struct LastCheck(Mutex<Option<CameFrom>>);

impl LastCheck {
    fn take(&self) -> Option<CameFrom> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }

    fn set(&self, found: Option<CameFrom>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = found;
    }
}

/// The commit each active workspace of one repository last snapshotted, as
/// its row says.
pub(crate) struct LastSnapshots(Vec<(Arc<WorkspaceEntry>, CommitIdHex)>);

impl Manager {
    /// The rows now. Read them before the reload a write resolves at: a row
    /// is written after its snapshot's operation, so the reloaded view has
    /// every operation the rows came from, and no row names a commit the
    /// view has yet to reach.
    pub(super) fn last_snapshots(&self, repo: RepoId) -> LastSnapshots {
        let rows = self
            .read_entries()
            .values()
            .filter_map(|entry| {
                let record = entry.record();
                let active = record.repo_id == repo && record.state == WorkspaceState::Active;
                let commit = record.commit_id.parse().ok()?;
                active.then(|| (Arc::clone(entry), commit))
            })
            .collect();
        LastSnapshots(rows)
    }
}

/// [`refresh_for_resolve`] for a write that takes no snapshot after it,
/// returning the rows to check the commit it resolves against
/// ([`LastSnapshots::refuse_moved`]).
pub(crate) async fn refresh_for_write(
    head: &mut RepoHead,
    manager: &Manager,
    import: &OpMeta,
) -> Result<LastSnapshots, ManagerError> {
    let last = manager.last_snapshots(head.id);
    refresh_for_resolve(head, import).await?;
    Ok(last)
}

impl LastSnapshots {
    /// Refuses a write on `commit` with [`RewriteError::WorkingCopyMoved`]
    /// when `repo`'s view has a workspace on it whose row names another
    /// commit, and `commit` does not hold that commit's files. A check that
    /// cannot read refuses too.
    pub(crate) async fn refuse_moved(
        &self,
        repo: &ReadonlyRepo,
        commit: &CommitIdHex,
    ) -> Result<(), RewriteError> {
        for (entry, last) in &self.0 {
            let id = entry.paths.id;
            let name = id.jj_workspace_name();
            if last == commit || reef_lib::jj::view_wc_commit(repo, &name).as_ref() != Some(commit)
            {
                continue;
            }
            let mut known = entry.last_check.take();
            let holds = reef_lib::jj::snapshot::holds_snapshot(repo, &name, last, &mut known)
                .await
                .inspect_err(|error| {
                    tracing::warn!(
                        workspace_id = %id,
                        error = %ErrorChain(error),
                        "cannot read how a workspace was moved off its last snapshot; refusing the write on its commit"
                    );
                })
                .unwrap_or(false);
            entry.last_check.set(known);
            if !holds {
                return Err(RewriteError::WorkingCopyMoved {
                    workspace: id.as_hex(),
                    from: last.clone(),
                    to: commit.clone(),
                });
            }
        }
        Ok(())
    }
}
