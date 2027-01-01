//! A store's refs as jj remote bookmarks (R4.03). A push reads from the view what it moves and
//! what it expects the store to hold, and records the one remote bookmark it moved. PR 11 adds
//! the import of the store's refs beside it.

use std::collections::HashSet;
use std::path::Path;

use futures::StreamExt as _;

use jj_lib::backend::{BackendError, CommitId};
use jj_lib::commit::Commit;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::{RefTarget, RemoteRef, RemoteRefState};
use jj_lib::ref_name::{RefName, RemoteName};
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use jj_lib::revset::ResolvedRevsetExpression;
use reef_objects::ObjectId;

use super::log::Describer;
use super::oplog::{OpMeta, STORE_PUSH_PREFIX};
use super::push::{BranchRef, PushError, PushUpdate, branch_update, move_from, range, reachable};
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

/// One commit a store remote is newly given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GivenCommit {
    /// The commit.
    pub id: ObjectId,
    /// Its root tree; `None` when it is conflicted and has several.
    pub tree: Option<ObjectId>,
}

/// What a push of one commit gives a store remote that it was not given before.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteRange {
    /// The commits `new` and the remote's bookmarks reach that none of the old heads does.
    pub commits: Vec<GivenCommit>,
    /// The remote's bookmarks as the view has them; one that is conflicted is listed once for
    /// each side.
    pub bookmarks: Vec<(String, ObjectId)>,
}

/// Those of `commits` this repository holds.
///
/// # Errors
///
/// The index cannot be read.
pub async fn held_of(
    repo: &ReadonlyRepo,
    commits: &[ObjectId],
) -> Result<HashSet<ObjectId>, PushError> {
    let mut found = HashSet::new();
    for &commit in commits {
        if repo.index().has_id(&commit_id(commit)).await? {
            found.insert(commit);
        }
    }
    Ok(found)
}

/// What a push of `new` to the store `remote` adds to what the remote was given up to `heads`:
/// the commits that `new` and the remote's bookmarks in the view reach and no head does. A head
/// this repository no longer holds counts as absent, which only adds commits.
///
/// # Errors
///
/// `new` is not held here, or the index cannot be read.
pub async fn remote_range(
    repo: &ReadonlyRepo,
    remote: &str,
    new: ObjectId,
    heads: &[ObjectId],
) -> Result<RemoteRange, PushError> {
    let mut bookmarks = Vec::new();
    for (name, remote_ref) in repo.view().remote_bookmarks(RemoteName::new(remote)) {
        for target in remote_ref.target.adds().flatten() {
            bookmarks.push((name.as_str().to_owned(), convert::commit_id(target)?));
        }
    }
    let targets: Vec<ObjectId> = bookmarks
        .iter()
        .map(|&(_, target)| target)
        .chain([new])
        .collect();
    let targets: Vec<CommitId> = held_of(repo, &targets)
        .await?
        .into_iter()
        .map(commit_id)
        .collect();
    let mut old: Vec<CommitId> = held_of(repo, heads)
        .await?
        .into_iter()
        .map(commit_id)
        .collect();
    old.push(repo.store().root_commit_id().clone());
    held(repo, &commit_id(new)).await?;
    let expression =
        ResolvedRevsetExpression::commits(old).range(&ResolvedRevsetExpression::commits(targets));
    let revset = expression.evaluate(repo)?;
    let mut stream = revset.stream();
    let mut commits = Vec::new();
    while let Some(id) = stream.next().await {
        let id = id?;
        let commit = repo.store().get_commit_async(&id).await?;
        commits.push(GivenCommit {
            id: convert::commit_id(&id)?,
            tree: commit
                .tree_ids()
                .as_resolved()
                .map(convert::tree_id)
                .transpose()?,
        });
    }
    Ok(RemoteRange { commits, bookmarks })
}

/// Those of `commits` that one of `heads` reaches. An id this repository does not hold is
/// reached by none, and reaches nothing.
///
/// # Errors
///
/// The index cannot be read.
pub async fn reached_by(
    repo: &ReadonlyRepo,
    heads: &[ObjectId],
    commits: &[ObjectId],
) -> Result<HashSet<ObjectId>, PushError> {
    let heads: Vec<CommitId> = held_of(repo, heads)
        .await?
        .into_iter()
        .map(commit_id)
        .collect();
    let commits: Vec<CommitId> = held_of(repo, commits)
        .await?
        .into_iter()
        .map(commit_id)
        .collect();
    if heads.is_empty() {
        return Ok(HashSet::new());
    }
    let found = reachable(repo, &heads, commits).await?;
    found.iter().map(|id| Ok(convert::commit_id(id)?)).collect()
}

/// Those of the `changes` that have a commit visible here which one of `heads` reaches: the
/// change is under a bookmark, by its own commit or by a rewrite of it, as a landing makes.
///
/// # Errors
///
/// The index cannot be read.
pub async fn changes_reached(
    repo: &ReadonlyRepo,
    heads: &[ObjectId],
    changes: &[String],
) -> Result<HashSet<String>, PushError> {
    let mut visible = Vec::new();
    for change in changes {
        let Some(id) = jj_lib::backend::ChangeId::try_from_hex(change) else {
            continue;
        };
        let targets = repo.resolve_change_id(&id).await?;
        let commits = targets
            .iter()
            .flat_map(jj_lib::index::ResolvedChangeTargets::visible_with_offsets);
        for (_, commit) in commits {
            visible.push((change, convert::commit_id(commit)?));
        }
    }
    let commits: Vec<ObjectId> = visible.iter().map(|&(_, commit)| commit).collect();
    let reached = reached_by(repo, heads, &commits).await?;
    Ok(visible
        .into_iter()
        .filter(|(_, commit)| reached.contains(commit))
        .map(|(change, _)| change.clone())
        .collect())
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
