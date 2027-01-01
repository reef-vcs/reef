//! A store's refs as jj remote bookmarks (R4.03). A push reads from the view what it moves and
//! what it expects the store to hold, and records the one remote bookmark it moved. PR 11 adds
//! the import of the store's refs beside it.

use std::collections::HashSet;
use std::path::Path;

use jj_lib::backend::{BackendError, CommitId};
use jj_lib::commit::Commit;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::{RefTarget, RemoteRef, RemoteRefState};
use jj_lib::ref_name::{RefName, RemoteName};
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use reef_objects::ObjectId;

use super::log::Describer;
use super::oplog::{OpMeta, STORE_PUSH_PREFIX};
use super::push::{BranchRef, PushError, PushUpdate, branch_update, move_from, range};
use super::reef_backend::convert;
use super::repo::{ChangeIdHex, OperationIdHex, Repo};
use super::revset::RevsetScope;

/// One local bookmark, as a push of it to a store finds the view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BookmarkPush {
    /// The commit the local bookmark names.
    pub new: ObjectId,
    /// Where the view has the remote's bookmark: what this repository last saw on the store.
    /// `None`: it saw none.
    pub expected: Option<ObjectId>,
    /// The move is not a fast-forward, and the git push's rule allows it: a rewrite of the
    /// same change, or forced.
    pub rewrites: bool,
}

fn commit_id(commit: ObjectId) -> CommitId {
    CommitId::new(commit.as_bytes().to_vec())
}

/// The description of the operation that records a push of `bookmark` to `remote`.
pub fn store_push_description(bookmark: &str, remote: &str) -> String {
    format!("{STORE_PUSH_PREFIX}{bookmark} to {remote}")
}

async fn held(repo: &ReadonlyRepo, commit: &CommitId) -> Result<Commit, PushError> {
    match repo.store().get_commit_async(commit).await {
        Err(BackendError::ObjectNotFound { .. }) => Err(PushError::NotHeld(commit.hex())),
        found => Ok(found?),
    }
}

/// What a push of the local bookmark `bookmark` to the store `remote` would do. The move is
/// judged by the git push's rule, from where the view has the remote's bookmark, or from
/// `sent`: a commit the store holds under the ref though the view has not recorded it.
///
/// # Errors
///
/// The bookmark is absent or conflicted, the remote's is conflicted, `sent` is not held here,
/// or the move is neither a fast-forward nor a rewrite of the same change and `force` is not
/// set.
pub async fn plan_bookmark_push(
    repo: &ReadonlyRepo,
    remote: &str,
    bookmark: &str,
    force: bool,
    sent: Option<ObjectId>,
) -> Result<BookmarkPush, PushError> {
    let name = RefName::new(bookmark);
    let local = repo.view().get_local_bookmark(name);
    if local.is_absent() {
        return Err(PushError::DestinationNotFound(bookmark.to_owned()));
    }
    let Some(commit) = local.as_normal().cloned() else {
        return Err(PushError::DestinationConflicted(bookmark.to_owned()));
    };
    let change = ChangeIdHex::of(held(repo, &commit).await?.change_id());
    let mut changes = HashSet::from([change.clone()]);
    // The range is long on a large history, and the rule reads it only for a move that is not a
    // fast-forward.
    let remote_ref = repo
        .view()
        .get_remote_bookmark(name.to_remote_symbol(RemoteName::new(remote)));
    let sent = sent.map(commit_id);
    if let Some(sent) = &sent {
        held(repo, sent).await?;
    }
    if let Some(previous) = sent.as_ref().or(remote_ref.target.as_normal())
        && !(repo.index().has_id(previous).await?
            && repo.index().is_ancestor(previous, &commit).await?)
    {
        let range = range(repo, remote, &commit, usize::MAX).await?;
        changes.extend(range.into_iter().map(|commit| commit.change));
    }
    let scope = RevsetScope {
        workspace: None,
        user_email: "",
        root: Path::new("/"),
    };
    let describer = Describer::new(repo, &scope)?;
    let at = BranchRef {
        remote,
        branch: bookmark,
        commit: &commit,
        change: &change,
        force,
    };
    let (previous, update) = match sent {
        Some(sent) => {
            let update = move_from(repo, &describer, &at, Some(&sent), &changes).await?;
            (Some(sent), update)
        }
        None => branch_update(repo, &describer, &at, &changes).await?,
    };
    Ok(BookmarkPush {
        new: convert::commit_id(&commit)?,
        expected: previous.as_ref().map(convert::commit_id).transpose()?,
        rewrites: matches!(update, PushUpdate::Rewritten | PushUpdate::Forced),
    })
}

/// The change id of `commit`, which names its change ref on a store.
///
/// # Errors
///
/// The repository does not hold the commit.
pub async fn change_of(repo: &ReadonlyRepo, commit: ObjectId) -> Result<ChangeIdHex, PushError> {
    let held = held(repo, &commit_id(commit)).await?;
    Ok(ChangeIdHex::of(held.change_id()))
}

impl Repo {
    /// Records that the store `remote` has `bookmark` at `to`, as the tracked remote bookmark,
    /// in one operation. Nothing is written when the view says so already, or when it no longer
    /// has the bookmark at `from`, where the push found it: something newer was recorded
    /// meanwhile.
    ///
    /// # Errors
    ///
    /// The operation cannot be written.
    pub async fn record_remote_bookmark(
        &mut self,
        remote: &str,
        bookmark: &str,
        from: Option<ObjectId>,
        to: ObjectId,
        meta: &OpMeta,
    ) -> Result<Option<OperationIdHex>, PushError> {
        let symbol = RefName::new(bookmark).to_remote_symbol(RemoteName::new(remote));
        let held = &self.repo.view().get_remote_bookmark(symbol).target;
        let from = from.map_or_else(RefTarget::absent, |id| RefTarget::normal(commit_id(id)));
        if *held != from {
            return Ok(None);
        }
        let mut tx = self.repo.start_transaction();
        tx.repo_mut().set_remote_bookmark(
            symbol,
            RemoteRef {
                target: RefTarget::normal(commit_id(to)),
                state: RemoteRefState::Tracked,
            },
        );
        if !tx.repo().has_changes() {
            return Ok(None);
        }
        self.repo = meta.commit(tx).await?;
        Ok(Some(OperationIdHex::of(self.repo.op_id())))
    }
}
