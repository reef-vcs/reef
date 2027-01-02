//! A store's refs as jj remote bookmarks (R4.03). A push reads from the view what it moves and
//! what it expects the store to hold, and records the one remote bookmark it moved. PR 11 adds
//! the import of the store's refs beside it.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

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

/// One commit and the tree a store holds with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GivenCommit {
    /// The commit.
    pub id: ObjectId,
    /// Its root tree; `None` when it is conflicted and has several.
    pub tree: Option<ObjectId>,
}

/// A commit a push gave a store, kept so that later pushes know what the store was given:
/// everything the tips reach.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tip {
    /// The commit.
    pub commit: ObjectId,
    /// Its parents, which take its place once it is no longer held here.
    pub parents: Vec<ObjectId>,
}

/// What one push does to what a store was given.
#[derive(Debug)]
pub struct Given {
    /// The commits the store is newly given.
    pub commits: Vec<GivenCommit>,
    /// The tips after the push: no one of them reaches another.
    pub tips: Vec<Tip>,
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
    for id in held_ids(repo, commits).await? {
        found.insert(convert::commit_id(&id)?);
    }
    Ok(found)
}

async fn held_ids(repo: &ReadonlyRepo, commits: &[ObjectId]) -> Result<Vec<CommitId>, PushError> {
    let mut found = Vec::new();
    for &commit in commits {
        let commit = commit_id(commit);
        if repo.index().has_id(&commit).await? {
            found.push(commit);
        }
    }
    Ok(found)
}

async fn given_commit(repo: &ReadonlyRepo, id: &CommitId) -> Result<GivenCommit, PushError> {
    let commit = repo.store().get_commit_async(id).await?;
    Ok(GivenCommit {
        id: convert::commit_id(id)?,
        tree: commit
            .tree_ids()
            .as_resolved()
            .map(convert::tree_id)
            .transpose()?,
    })
}

async fn commits_of(
    repo: &ReadonlyRepo,
    expression: &Arc<ResolvedRevsetExpression>,
) -> Result<Vec<CommitId>, PushError> {
    let revset = expression.clone().evaluate(repo)?;
    let mut stream = revset.stream();
    let mut commits = Vec::new();
    while let Some(id) = stream.next().await {
        commits.push(id?);
    }
    Ok(commits)
}

/// What a push of `new` gives a store that was given everything `tips` reach: the commits that
/// `new` reaches and no tip does, and the tips afterwards.
///
/// A tip this repository no longer holds is replaced by those of its parents it does hold.
/// What is below a parent that is gone too is no longer known to have been given.
///
/// # Errors
///
/// `new` is not held here, or the index or a commit cannot be read.
pub async fn give(repo: &ReadonlyRepo, new: ObjectId, tips: &[Tip]) -> Result<Given, PushError> {
    held(repo, &commit_id(new)).await?;
    let root = repo.store().root_commit_id().clone();
    let mut before = Vec::new();
    for tip in tips {
        let held_tip = held_ids(repo, &[tip.commit]).await?;
        if held_tip.is_empty() {
            before.extend(held_ids(repo, &tip.parents).await?);
        } else {
            before.extend(held_tip);
        }
    }
    before.push(root.clone());
    let range = ResolvedRevsetExpression::commits(before.clone())
        .range(&ResolvedRevsetExpression::commits(vec![commit_id(new)]));
    let mut commits = Vec::new();
    for id in commits_of(repo, &range).await? {
        commits.push(given_commit(repo, &id).await?);
    }
    before.push(commit_id(new));
    let mut after = Vec::new();
    for id in commits_of(repo, &ResolvedRevsetExpression::commits(before).heads()).await? {
        if id == root {
            continue;
        }
        let commit = convert::commit_id(&id)?;
        let parents = if let Some(tip) = tips.iter().find(|tip| tip.commit == commit) {
            tip.parents.clone()
        } else {
            let read = repo.store().get_commit_async(&id).await?;
            read.parent_ids()
                .iter()
                .filter(|&parent| *parent != root)
                .map(convert::commit_id)
                .collect::<Result<_, _>>()?
        };
        after.push(Tip { commit, parents });
    }
    Ok(Given {
        commits,
        tips: after,
    })
}

/// Those of `commits` that one of `tips` reaches, which a store that was given the tips holds,
/// each with its tree. An id this repository does not hold is reached by none, and reaches
/// nothing.
///
/// # Errors
///
/// The index or a commit cannot be read.
pub async fn given_of(
    repo: &ReadonlyRepo,
    tips: &[ObjectId],
    commits: &[ObjectId],
) -> Result<Vec<GivenCommit>, PushError> {
    let tips = held_ids(repo, tips).await?;
    if tips.is_empty() {
        return Ok(Vec::new());
    }
    let commits = held_ids(repo, commits).await?;
    let mut given = Vec::new();
    for id in reachable(repo, &tips, commits).await? {
        given.push(given_commit(repo, &id).await?);
    }
    Ok(given)
}

/// Every commit of the change `change` that the index has, hidden ones among them: a describe
/// or an amend hides the commit it replaces.
///
/// # Errors
///
/// The index cannot be read.
pub async fn commits_of_change(
    repo: &ReadonlyRepo,
    change: &str,
) -> Result<Vec<ObjectId>, PushError> {
    let Some(change) = jj_lib::backend::ChangeId::try_from_hex(change) else {
        return Ok(Vec::new());
    };
    let Some(targets) = repo.resolve_change_id(&change).await? else {
        return Ok(Vec::new());
    };
    targets
        .targets
        .iter()
        .map(|(commit, _)| Ok(convert::commit_id(commit)?))
        .collect()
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
