//! A write acts on the commit that holds a workspace's files, or refuses
//! (#382, #569).
//!
//! A workspace's row names the commit its last snapshot left it on, and its
//! files are that commit's. The view can put the workspace on another
//! commit before its next snapshot: Reef's import of git refs, a `jj`
//! command at the root, or another request's write moved it. The next
//! snapshot checks that commit out when the move was a decision about the
//! row's commit, and otherwise diverges and keeps the files in a new commit
//! ([`reef_lib::jj::snapshot::came_from_snapshot`]). Until it runs, a write
//! on the view's commit after a move of the second kind would act on a
//! commit without the workspace's files.

use reef_lib::error::ErrorChain;
use reef_lib::jj::rewrite::RewriteError;
use reef_lib::jj::{CommitIdHex, OpMeta, ReadonlyRepo};

use super::create::refresh_for_resolve;
use super::{Manager, ManagerError};
use crate::model::{RepoId, WorkspaceId, WorkspaceState};
use crate::repo::RepoHead;

/// The commit each active workspace of one repository last snapshotted, as
/// its row says.
pub(crate) struct LastSnapshots(Vec<(WorkspaceId, CommitIdHex)>);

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
                active.then_some((record.id, commit))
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
    /// commit, and the workspace's next snapshot would not follow the move
    /// between the two. A check that cannot read the move refuses too.
    pub(crate) async fn refuse_moved(
        &self,
        repo: &ReadonlyRepo,
        commit: &CommitIdHex,
    ) -> Result<(), RewriteError> {
        for (id, last) in &self.0 {
            let name = id.jj_workspace_name();
            if last == commit || reef_lib::jj::view_wc_commit(repo, &name).as_ref() != Some(commit)
            {
                continue;
            }
            let followed = reef_lib::jj::snapshot::came_from_snapshot(repo, &name, last)
                .await
                .inspect_err(|error| {
                    tracing::warn!(
                        workspace_id = %id,
                        error = %ErrorChain(error),
                        "cannot read how a workspace was moved off its last snapshot; refusing the write on its commit"
                    );
                })
                .unwrap_or(false);
            if !followed {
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
