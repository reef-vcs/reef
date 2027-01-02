//! Undoing operations: [`Repo::revert_operation`] reverts exactly one
//! operation onto the head, as `jj op revert` does, refusing what it
//! cannot revert exactly (R2.03, ADR 0031). Changes built on what it takes
//! back are rebased as an amend of the change below would, keeping their
//! ids and their own diffs, and reported in [`Reverted`] (R3.26).
//! [`Repo::undo_last`] is Phase 1's restore of the head's parent, kept for
//! the spike's tests.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use futures::StreamExt as _;
use jj_lib::backend::{BackendError, CommitId, TreeId};
use jj_lib::index::ChangeIdIndex;
use jj_lib::merge::Merge;
use jj_lib::object_id::{HexPrefix, ObjectId as _, PrefixResolution};
use jj_lib::op_store::{OpStoreError, RefTarget, View};
use jj_lib::op_walk::closest_common_ancestors;
use jj_lib::operation::Operation;
use jj_lib::repo::{ReadonlyRepo, Repo as _, RepoLoaderError};
use jj_lib::revset::{ResolvedRevsetExpression, RevsetExpression};
use jj_lib::rewrite::{RebaseOptions, RebasedCommit};
use jj_lib::transaction::TransactionCommitError;
use jj_lib::working_copy::CheckoutError;

use super::effects::{bookmarks_of, visible_difference};
use super::old_ids::{self, OldIds};
use super::oplog::{
    ATTR_UNDO, OpKind, OpLogError, OpMeta, STORE_PUSH_PREFIX, UndoAttr, classify, entry,
};

pub use super::oplog::UndoneDependent;
use super::repo::{ChangeIdHex, CommitIdHex, OperationIdHex, ReadError, Repo};
use super::revset;
use super::snapshot::SnapshotError;
use crate::error::{Classify, ErrorKind, classify_by_source};

/// Description prefix jj uses for undo operations; `jj undo` reads it to
/// walk an undo stack.
pub const UNDO_OP_DESC_PREFIX: &str = "undo: restore to operation ";

/// Result of [`Repo::undo_last`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UndoOutcome {
    /// The snapshot operation taken first because the working copy had
    /// changes; `undone` is then this operation. `None` if nothing changed.
    pub snapshotted: Option<OperationIdHex>,
    /// The operation that was undone.
    pub undone: OperationIdHex,
    /// The operation whose view was restored.
    pub restored_to: OperationIdHex,
    /// The new head operation recording the undo.
    pub new_op: OperationIdHex,
}

/// Failure to undo an operation.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum UndoError {
    /// The head operation is the root operation.
    #[error("cannot undo the root operation")]
    RootOperation,
    /// The head operation merges divergent heads; jj refuses these too.
    #[error("cannot undo a merge operation")]
    MergeOperation,
    /// The operation being restored predates this workspace, so undoing would
    /// remove the workspace's working-copy commit. Nothing was written.
    #[error("cannot undo past the creation of workspace {0}")]
    WorkspaceNotInRestoredView(String),
    /// Snapshotting the working copy before the undo failed.
    #[error("failed to snapshot the working copy before undo")]
    Snapshot(#[from] SnapshotError),
    /// An operation or view could not be read.
    #[error("failed to read the operation log")]
    OpStore(#[from] OpStoreError),
    /// The undo operation could not be committed.
    #[error("failed to commit the undo operation")]
    Commit(#[from] TransactionCommitError),
    /// The restored working-copy commit could not be read.
    #[error(transparent)]
    Read(#[from] ReadError),
    /// Reading a commit failed.
    #[error("failed to read a commit")]
    Backend(#[from] BackendError),
    /// Updating the files on disk failed.
    #[error("failed to check out the restored working-copy commit")]
    Checkout(#[from] CheckoutError),
    /// An operation [`Repo::revert_operation`] never reverts.
    #[error("operation {op} cannot be undone: {why}")]
    NotUndoable {
        /// The operation.
        op: OperationIdHex,
        /// Why, as a phrase.
        why: &'static str,
    },
    /// Reverting the operation would take a landing back (R3.47, S-348): a
    /// commit it made visible is on a landed history, so the revert would
    /// abandon or rewrite it, or it created a protected bookmark or moved it
    /// onto a commit not under where it was, so the revert would move the
    /// bookmark off it.
    #[error(
        "operation {op} cannot be undone: it would take back commit {commit}, which landed on {bookmark}{}",
        landed_tail(*.moved_off)
    )]
    Landed {
        /// The operation.
        op: OperationIdHex,
        /// The landed commit the revert would take back.
        commit: CommitIdHex,
        /// The bookmark whose history holds it: `trunk()`'s or a landing
        /// destination's, `name@remote` for a remote-tracking one; for a
        /// recorded landed head, the destination it landed on.
        bookmark: String,
        /// Whether only a recorded landed head holds the commit: the
        /// bookmark was moved back, or the commit abandoned, after it
        /// landed (#480).
        moved_off: bool,
    },
    /// The operation is not an ancestor of the head.
    #[error("operation {0} is not in the history of the head operation")]
    NotInHistory(OperationIdHex),
    /// Something the operation changed has changed again since.
    #[error("operation {op} cannot be undone exactly: {what} has changed since")]
    Superseded {
        /// The operation.
        op: OperationIdHex,
        /// The first thing that moved, as a phrase.
        what: String,
    },
    /// Loading the repository at an operation, or merging, failed.
    #[error("failed to load the repository at an operation")]
    Load(#[from] RepoLoaderError),
    /// Reading the operation log or the index failed.
    #[error(transparent)]
    OpLog(#[from] OpLogError),
}

impl Classify for UndoError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::RootOperation
            | Self::MergeOperation
            | Self::WorkspaceNotInRestoredView(_)
            | Self::NotInHistory(_)
            | Self::Superseded { .. }
            | Self::Checkout(CheckoutError::ConcurrentCheckout) => ErrorKind::Conflict,
            Self::NotUndoable { .. } | Self::Landed { .. } => ErrorKind::InvalidArgument,
            Self::Load(error) => classify_by_source(error),
            Self::OpLog(error) => error.kind(),
            Self::Snapshot(error) => error.kind(),
            Self::Read(error) => error.kind(),
            Self::OpStore(error) => classify_by_source(error),
            Self::Commit(error) => classify_by_source(error),
            Self::Backend(error) => classify_by_source(error),
            Self::Checkout(error) => classify_by_source(error),
        }
    }
}

/// What [`UndoError::Landed`] adds when the bookmark moved off the commit
/// after it landed (#480).
fn landed_tail(moved_off: bool) -> &'static str {
    if moved_off {
        " and was later taken off it by hand"
    } else {
        ""
    }
}

/// How many changes an undo rebases built on what it takes back, at most:
/// more is refused before it writes (`OPERATION_NOT_UNDOABLE`).
pub const MAX_DEPENDENTS: usize = 256;

/// What [`Repo::revert_operation`] wrote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reverted {
    /// The operation that records the undo.
    pub op_id: OperationIdHex,
    /// The changes built on what it took back that it rebased, parents
    /// before the changes above them.
    pub dependents: Vec<UndoneDependent>,
}

/// A commit the rebase moved, as its callback saw it.
struct Moved {
    old: CommitId,
    change: ChangeIdHex,
    /// The old commit's parents, before the rebase.
    parents: Vec<CommitId>,
    /// The old commit's tree.
    tree: Merge<TreeId>,
    new: CommitId,
    conflicted: bool,
}

/// What [`Repo::revert_operation`] needs to know before it writes: the
/// jj workspaces the revert would move.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RevertPlan {
    /// The operation to revert.
    pub op_id: OperationIdHex,
    /// The jj workspaces whose working copy the operation moved, or whose
    /// working-copy commit descends from a commit it made visible: those
    /// the revert moves, sorted.
    pub workspaces: Vec<String>,
}

/// What an operation changed, as a revert checks it.
struct Changed {
    op: Operation,
    parent: Operation,
    /// Commits visible after it and not before.
    added: Vec<CommitId>,
    /// Commits visible before it and not after.
    removed: Vec<CommitId>,
    /// The change of each commit it added or removed, by commit id.
    changes: HashMap<CommitId, ChangeIdHex>,
    /// The bookmarks it moved.
    bookmarks: Vec<MovedBookmark>,
    /// `(name, target after)` of the local tags it moved.
    tags: Vec<(String, RefTarget)>,
    /// `(workspace, working-copy commit after)` of the working copies it
    /// moved.
    working_copies: Vec<(String, CommitId)>,
}

/// A bookmark an operation moved.
struct MovedBookmark {
    /// `None` for a local bookmark.
    remote: Option<String>,
    name: String,
    before: RefTarget,
    after: RefTarget,
}

impl MovedBookmark {
    /// `name`, or `name@remote`.
    fn label(&self) -> String {
        self.remote.as_ref().map_or(self.name.clone(), |remote| {
            format!("{}@{remote}", self.name)
        })
    }
}

/// Refuses an operation [`Repo::revert_operation`] never reverts: the root,
/// a merge of concurrent operations, one that adds or forgets a jj
/// workspace, a Reef workspace move, and one that changed git refs or
/// git's `HEAD`. One that records lifecycle transitions is reverted only
/// `with_transitions`: by the daemon, recording their inverse in the same
/// operation.
pub async fn undoable(op: &Operation, with_transitions: bool) -> Result<(), UndoError> {
    let refuse = |why| {
        Err(UndoError::NotUndoable {
            op: OperationIdHex::of(op.id()),
            why,
        })
    };
    let parents = op.parents().await?;
    let parent = match parents.as_slice() {
        [] => return refuse("it is the root operation"),
        [parent] => parent,
        _ => return refuse("it merges concurrent operations"),
    };
    let (after, before) = (op.view().await?, parent.view().await?);
    let (after, before) = (after.store_view(), before.store_view());
    let names = |view: &View| view.wc_commit_ids.keys().cloned().collect::<BTreeSet<_>>();
    if names(after) != names(before) {
        return refuse("it adds or forgets a workspace; release or create one instead");
    }
    if classify(&entry(op)).kind == Some(OpKind::MoveWorkspace) && !op.metadata().is_snapshot {
        return refuse("it moves a workspace; move the workspace back instead");
    }
    // A batch's trial commits are the landing service's (R3.14).
    if classify(&entry(op)).kind == Some(OpKind::Batch) {
        return refuse(
            "the landing service owns trial commits; withdraw a change to take it out of its batch",
        );
    }
    // A publish pushed to a git remote (#258), or a push to a store (R4.03);
    // undoing the bookmarks would not unpush it.
    if classify(&entry(op)).kind == Some(OpKind::Publish) {
        if op.metadata().description.starts_with(STORE_PUSH_PREFIX) {
            return refuse("a push moved a bookmark on a store; move the bookmark and push again");
        }
        return refuse(
            "a publish pushed to a git remote; publish again, or delete the branch on the host (`git push <remote> --delete <branch>`)",
        );
    }
    // A fetch records what a git remote has (#259); undoing it would make
    // the view disagree with the refs git fetched.
    if classify(&entry(op)).kind == Some(OpKind::Fetch) {
        return refuse("a fetch records what the git remote has; fetch again instead");
    }
    // The daemon reverts a lifecycle transition in its own rows (R3.09); a
    // view revert would leave them as they are.
    if !with_transitions
        && op
            .metadata()
            .attributes
            .contains_key(super::oplog::ATTR_LIFECYCLE)
    {
        return refuse("it records a lifecycle transition, which only the daemon undoes");
    }
    // A comment's operation records what someone said or did with an
    // instruction (R3.12); a delivered instruction cannot be unsent.
    if op
        .metadata()
        .attributes
        .contains_key(super::oplog::ATTR_COMMENT)
    {
        return refuse(
            "it records comments; cancel an instruction with `reef comment cancel` instead",
        );
    }
    // An assignment's rows are the daemon's (R3.27); its operations only
    // announce them and change nothing a view revert could undo.
    if op
        .metadata()
        .attributes
        .contains_key(super::oplog::ATTR_CONFLICT)
    {
        return refuse(
            "it records conflict assignments; release or assign the conflict instead (reef conflict)",
        );
    }
    let git = |view: &View| {
        (
            view.git_refs.clone(),
            view.git_heads.clone(),
            view.remote_views
                .iter()
                .find(|(remote, _)| remote.as_str() == revset::GIT_REMOTE)
                .map(|(_, remote)| remote.clone()),
        )
    };
    if git(after) != git(before) {
        return refuse("it changed git refs or git's HEAD");
    }
    Ok(())
}

/// Loads `op` by id and refuses it unless it is [`undoable`] and an
/// ancestor of `head`'s operation.
async fn load_revertible(
    head: &ReadonlyRepo,
    op_id: &OperationIdHex,
    with_transitions: bool,
) -> Result<Operation, UndoError> {
    let op = head.loader().load_operation(&op_id.to_id()).await?;
    undoable(&op, with_transitions).await?;
    let common = closest_common_ancestors([op.clone()], [head.operation().clone()]).await?;
    if !matches!(common.as_slice(), [only] if only.id() == op.id()) {
        return Err(UndoError::NotInHistory(op_id.clone()));
    }
    Ok(op)
}

/// What `op` changed, over `head`'s index (which holds every commit of an
/// ancestor of the head).
async fn changed(head: &ReadonlyRepo, op: Operation) -> Result<Changed, UndoError> {
    let parent = op.parents().await?.remove(0);
    let (after_view, before_view) = (op.view().await?, parent.view().await?);
    let (after, before) = (after_view.store_view(), before_view.store_view());
    let heads = |view: &View| view.head_ids.iter().cloned().collect::<Vec<_>>();
    let (after_heads, before_heads) = (heads(after), heads(before));
    let added = visible_difference(head, &after_heads, &before_heads).await?;
    let removed = visible_difference(head, &before_heads, &after_heads).await?;
    let mut changes = HashMap::new();
    for (commit, change) in added.iter().chain(&removed) {
        changes.insert(commit.clone(), ChangeIdHex::of(change));
    }
    let added = added.into_iter().map(|(commit, _)| commit).collect();
    let removed = removed.into_iter().map(|(commit, _)| commit).collect();
    let absent = RefTarget::absent();
    let (after_refs, before_refs) = (bookmarks_of(after), bookmarks_of(before));
    let mut bookmarks = Vec::new();
    for key in after_refs
        .keys()
        .chain(before_refs.keys())
        .collect::<BTreeSet<_>>()
    {
        let now = after_refs.get(key).copied().unwrap_or(&absent);
        let was = before_refs.get(key).copied().unwrap_or(&absent);
        if was != now {
            let (remote, name) = key;
            bookmarks.push(MovedBookmark {
                remote: remote.map(str::to_owned),
                name: (*name).to_owned(),
                before: was.clone(),
                after: now.clone(),
            });
        }
    }
    let mut tags = Vec::new();
    for name in after
        .local_tags
        .keys()
        .chain(before.local_tags.keys())
        .collect::<BTreeSet<_>>()
    {
        let now = after.local_tags.get(name).unwrap_or(&absent);
        if before.local_tags.get(name).unwrap_or(&absent) != now {
            tags.push((name.as_str().to_owned(), now.clone()));
        }
    }
    let working_copies = after
        .wc_commit_ids
        .iter()
        .filter(|(name, id)| before.wc_commit_ids.get(*name) != Some(*id))
        .map(|(name, id)| (name.as_str().to_owned(), id.clone()))
        .collect();
    Ok(Changed {
        op,
        parent,
        added,
        removed,
        changes,
        bookmarks,
        tags,
        working_copies,
    })
}

/// Whether `commit` is visible in `index`, the change id index of a view.
async fn visible_in(
    head: &ReadonlyRepo,
    index: &dyn ChangeIdIndex,
    commit: &CommitId,
) -> Result<bool, UndoError> {
    let change = head
        .store()
        .get_commit_async(commit)
        .await?
        .change_id()
        .clone();
    let resolved = index
        .resolve_prefix(&HexPrefix::from_id(&change))
        .await
        .map_err(index_error)?;
    Ok(match resolved {
        PrefixResolution::SingleMatch(targets) => targets.has_visible(commit),
        PrefixResolution::NoMatch | PrefixResolution::AmbiguousMatch => false,
    })
}

/// The first thing `changed` touched that is no longer as it left it at
/// `head`, as a phrase; `None` when the operation can be reverted exactly.
async fn moved_since(head: &ReadonlyRepo, changed: &Changed) -> Result<Option<String>, UndoError> {
    let view = head.view();
    let heads: Vec<CommitId> = view.heads().iter().cloned().collect();
    let index = head
        .readonly_index()
        .change_id_index(&mut heads.iter())
        .map_err(index_error)?;
    for commit in &changed.added {
        if !visible_in(head, &*index, commit).await? {
            return Ok(Some(format!("commit {} it made visible", commit.hex())));
        }
    }
    for commit in &changed.removed {
        if visible_in(head, &*index, commit).await? {
            return Ok(Some(format!("commit {} it hid", commit.hex())));
        }
    }
    let now = bookmarks_of(view.store_view());
    let absent = RefTarget::absent();
    for moved in &changed.bookmarks {
        if now
            .get(&(moved.remote.as_deref(), moved.name.as_str()))
            .copied()
            .unwrap_or(&absent)
            != &moved.after
        {
            return Ok(Some(format!("bookmark {}", moved.label())));
        }
    }
    for (name, target) in &changed.tags {
        if view
            .store_view()
            .local_tags
            .iter()
            .find(|(n, _)| n.as_str() == name)
            .map_or(&absent, |(_, t)| t)
            != target
        {
            return Ok(Some(format!("tag {name}")));
        }
    }
    for (name, commit) in &changed.working_copies {
        let current = view
            .wc_commit_ids()
            .iter()
            .find(|(n, _)| n.as_str() == name)
            .map(|(_, id)| id);
        if current != Some(commit) {
            return Ok(Some(format!("the working copy of {name}")));
        }
    }
    Ok(None)
}

/// What the daemon's landing records add to the history an undo never
/// moves (S-348), beside `trunk()`'s.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Landings {
    /// The bookmarks a landing landed on, or is queued to land on: each
    /// side of each, local and on every remote, is protected as `trunk()`'s
    /// bookmarks are.
    pub destinations: revset::Destinations,
    /// `(destination, head)` of each landing that landed: the destination's
    /// head after it, protected after the bookmark is renamed, deleted,
    /// moved back or conflicted.
    pub landed: Vec<(String, CommitIdHex)>,
}

impl Default for Landings {
    /// No landing: only `trunk()`'s history is kept.
    fn default() -> Landings {
        Landings {
            destinations: revset::Destinations::none(),
            landed: Vec::new(),
        }
    }
}

fn index_error(error: impl std::error::Error + Send + Sync + 'static) -> UndoError {
    UndoError::Backend(BackendError::Other(error.into()))
}

/// The names of the bookmarks whose history an undo never moves:
/// [`revset::trunk_names`], then `landings.destinations`.
fn protected_names(head: &ReadonlyRepo, landings: &Landings) -> Vec<String> {
    let mut names = revset::trunk_names(head);
    for name in landings.destinations.names() {
        if !names.contains(name) {
            names.push(name.clone());
        }
    }
    names
}

/// The heads of the history an undo never moves at `head`, each with the
/// bookmark that holds it: every side of each of `names`, local and on
/// every remote (git's own refs aside), whether or not it is ahead of the
/// local one; then each recorded landed head the index holds.
struct LandedHeads {
    /// Each head and the bookmark that holds it, one per commit, the
    /// bookmarks' sides first.
    heads: Vec<(String, CommitId)>,
    /// The index in `heads` where the recorded landed heads start.
    recorded_from: usize,
}

async fn landed_heads(
    head: &ReadonlyRepo,
    names: &[String],
    landings: &Landings,
) -> Result<LandedHeads, UndoError> {
    let mut heads = revset::destination_heads(head, names);
    let mut seen: HashSet<CommitId> = heads.iter().map(|(_, id)| id.clone()).collect();
    let recorded_from = heads.len();
    // A landing recorded before a migration holds a git id: translated through the record
    // too, since a head here only protects.
    let old = OldIds::of(head)?;
    for (destination, commit) in &landings.landed {
        let mut id = commit.to_id();
        if let Some(old) = &old {
            id = old_ids::protected_commit(old, &id)?;
        }
        if id.as_bytes().len() != head.store().commit_id_length() {
            continue;
        }
        if head.index().has_id(&id).await.map_err(index_error)? && seen.insert(id.clone()) {
            heads.push((destination.clone(), id));
        }
    }
    Ok(LandedHeads {
        heads,
        recorded_from,
    })
}

/// Refuses reverting `changed` when it would take a landing back (S-348):
/// when a protected bookmark ([`protected_names`], local or on a remote
/// other than git's) it moved now holds a commit that is not under where
/// it was before, so the revert would move the bookmark off it (a landing
/// made outside Reef, such as `jj bookmark set main`); or when a commit it
/// made visible is an ancestor of, or one of, the [`landed_heads`], so the
/// revert would abandon or rewrite it and move a bookmark off what landed,
/// or hide what a remote holds. Other bookmarks, a published review
/// branch's, do not count. The second is one evaluation of
/// `added & ::heads`; naming the bookmark walks only on a refusal.
async fn refuse_landed(
    head: &ReadonlyRepo,
    changed: &Changed,
    landings: &Landings,
) -> Result<(), UndoError> {
    if changed.added.is_empty() && changed.bookmarks.is_empty() {
        return Ok(());
    }
    let landed = |commit: &CommitId, bookmark: String, moved_off: bool| UndoError::Landed {
        op: OperationIdHex::of(changed.op.id()),
        commit: CommitIdHex::of(commit),
        bookmark,
        moved_off,
    };
    let names = protected_names(head, landings);
    for moved in &changed.bookmarks {
        if !names.contains(&moved.name) {
            continue;
        }
        'held: for id in moved.after.adds().flatten() {
            for was in moved.before.adds().flatten() {
                if head
                    .index()
                    .is_ancestor(id, was)
                    .await
                    .map_err(index_error)?
                {
                    continue 'held;
                }
            }
            // Only a recorded landed head holds it when no protected
            // bookmark does now: the bookmark was moved back, or the commit
            // abandoned, after it landed (#480).
            let heads = landed_heads(head, &names, landings).await?;
            let mut moved_off = true;
            for (index, (_, held)) in heads.heads.iter().enumerate() {
                if index >= heads.recorded_from {
                    break;
                }
                if head
                    .index()
                    .is_ancestor(id, held)
                    .await
                    .map_err(index_error)?
                {
                    moved_off = false;
                    break;
                }
            }
            return Err(landed(id, moved.label(), moved_off));
        }
    }
    if changed.added.is_empty() {
        return Ok(());
    }
    let heads = landed_heads(head, &names, landings).await?;
    let ids: Vec<CommitId> = heads.heads.iter().map(|(_, id)| id.clone()).collect();
    let under = ResolvedRevsetExpression::commits(changed.added.clone())
        .intersection(&ResolvedRevsetExpression::commits(ids).ancestors())
        .evaluate(head)
        .map_err(index_error)?;
    // Prefer a commit a protected bookmark still holds, so the message names
    // one the flag describes when an operation made several (#480).
    let mut on_bookmark: Option<(CommitId, Option<(usize, &String)>)> = None;
    let mut first: Option<(CommitId, Option<(usize, &String)>)> = None;
    let mut under = under.stream();
    while let Some(commit) = under.next().await.transpose().map_err(index_error)? {
        let mut holder = None;
        for (index, (bookmark, id)) in heads.heads.iter().enumerate() {
            if head
                .index()
                .is_ancestor(&commit, id)
                .await
                .map_err(index_error)?
            {
                holder = Some((index, bookmark));
                break;
            }
        }
        if holder.is_some_and(|(index, _)| index < heads.recorded_from) {
            on_bookmark = Some((commit, holder));
            break;
        }
        if first.is_none() {
            first = Some((commit, holder));
        }
    }
    let Some((commit, holder)) = on_bookmark.or(first) else {
        return Ok(());
    };
    // Only a recorded landed head holds it: the bookmark was moved back, or
    // the commit abandoned, after it landed (#480).
    let moved_off = holder.is_some_and(|(index, _)| index >= heads.recorded_from);
    // The evaluation found it under one of `heads`: refuse even if no
    // single walk names which.
    let bookmark = holder
        .map(|(_, name)| name)
        .or_else(|| heads.heads.first().map(|(name, _)| name));
    Err(landed(
        &commit,
        bookmark.cloned().unwrap_or_default(),
        moved_off,
    ))
}

/// The operation [`plan_revert`] and [`check_revert`] judge, loaded and
/// already refused for everything but a later move.
async fn planned(
    head: &Arc<ReadonlyRepo>,
    op_id: &OperationIdHex,
    with_transitions: bool,
    landings: &Landings,
) -> Result<Changed, UndoError> {
    let op = load_revertible(head, op_id, with_transitions).await?;
    let changed = changed(head, op).await?;
    refuse_landed(head, &changed, landings).await?;
    Ok(changed)
}

/// The plan for reverting `changed` at `head`: the workspaces the revert
/// would move.
async fn plan_of(
    head: &Arc<ReadonlyRepo>,
    op_id: &OperationIdHex,
    changed: &Changed,
) -> Result<RevertPlan, UndoError> {
    let mut workspaces: BTreeSet<String> = changed
        .working_copies
        .iter()
        .map(|(name, _)| name.clone())
        .collect();
    for (name, wc) in head.view().wc_commit_ids() {
        for commit in &changed.added {
            if head
                .index()
                .is_ancestor(commit, wc)
                .await
                .map_err(index_error)?
            {
                workspaces.insert(name.as_str().to_owned());
                break;
            }
        }
    }
    Ok(RevertPlan {
        op_id: op_id.clone(),
        workspaces: workspaces.into_iter().collect(),
    })
}

/// Plans reverting `op_id` at `head`: refuses an operation that is not
/// [`undoable`] (`with_transitions`), not in the head's history, or that
/// made a commit on a landed history ([`UndoError::Landed`], with what
/// `landings` recorded), and lists the workspaces the revert
/// would move. Whether it is superseded is checked when it is written,
/// after the caller has snapshotted those workspaces.
pub async fn plan_revert(
    head: &Arc<ReadonlyRepo>,
    op_id: &OperationIdHex,
    with_transitions: bool,
    landings: &Landings,
) -> Result<RevertPlan, UndoError> {
    let changed = planned(head, op_id, with_transitions, landings).await?;
    plan_of(head, op_id, &changed).await
}

/// Checks what `Repo::revert_operation` would refuse for `op_id` at `head`
/// before it writes, without writing: [`plan_revert`]'s refusals, then
/// whether something the operation changed changed again since
/// ([`UndoError::Superseded`]), which the revert checks after snapshotting
/// its workspaces. The dry run the web UI reads before it offers Undo
/// (#480); the undo itself keeps its own checks.
pub async fn check_revert(
    head: &Arc<ReadonlyRepo>,
    op_id: &OperationIdHex,
    with_transitions: bool,
    landings: &Landings,
) -> Result<RevertPlan, UndoError> {
    let changed = planned(head, op_id, with_transitions, landings).await?;
    if let Some(what) = moved_since(head, &changed).await? {
        return Err(UndoError::Superseded {
            op: op_id.clone(),
            what,
        });
    }
    plan_of(head, op_id, &changed).await
}

impl Repo {
    /// Reverts exactly the operation `op_id` onto the head, as `jj op
    /// revert` does, in one operation recorded with `meta`, which this
    /// [`Repo`] adopts: a three-way merge of the views from the operation
    /// back to its parent, descendants rebased. What it created is
    /// abandoned or rewritten back, what it hid comes back, and the
    /// bookmarks and working copies it moved go back; later operations
    /// stay. Returns the new operation with the changes built on what it
    /// took back that it rebased, `None` when there was nothing to revert.
    ///
    /// A change created on one of the operation's commits afterwards is a
    /// *dependent*: it keeps its change id and its own diff, jj's conflict
    /// in its tree when the diff no longer applies, and is listed in
    /// [`Reverted`] and in the operation's `meta.undo`. A change the
    /// operation rebased itself comes back exactly and is not one; nor is
    /// an empty change (its tree equals its parent's), which moves with no
    /// mark. More than [`MAX_DEPENDENTS`] are refused before anything is
    /// written ([`UndoError::NotUndoable`]).
    ///
    /// Refuses an operation that is not [`undoable`] (with transitions when
    /// `meta` records some), not in the head's
    /// history ([`UndoError::NotInHistory`]), one that made a commit on a
    /// landed history ([`UndoError::Landed`], as [`plan_revert`] with
    /// `landings`), or superseded: something it
    /// changed has changed again since ([`UndoError::Superseded`]), where
    /// `jj op revert` would merge, usually leaving changes divergent.
    #[tracing::instrument(skip_all, fields(repo = %self.workspace_root().display(), op_id = %op_id))]
    pub async fn revert_operation(
        &mut self,
        op_id: &OperationIdHex,
        meta: &OpMeta,
        landings: &Landings,
    ) -> Result<Option<Reverted>, UndoError> {
        let op = load_revertible(&self.repo, op_id, !meta.transitions.is_empty()).await?;
        let changed = changed(&self.repo, op).await?;
        refuse_landed(&self.repo, &changed, landings).await?;
        if let Some(what) = moved_since(&self.repo, &changed).await? {
            return Err(UndoError::Superseded {
                op: op_id.clone(),
                what,
            });
        }
        let loader = self.repo.loader();
        let at_op = loader.load_at(&changed.op).await?;
        let at_parent = loader.load_at(&changed.parent).await?;
        let mut tx = self.repo.start_transaction();
        tx.repo_mut().merge(&at_op, &at_parent).await?;
        let mut moved = Vec::new();
        tx.repo_mut()
            .rebase_descendants_with_options(
                &RevsetExpression::none(),
                &RebaseOptions::default(),
                |old, rebased| {
                    let RebasedCommit::Rewritten(new) = rebased else {
                        // `EmptyBehavior::Keep` keeps every moved commit.
                        return;
                    };
                    moved.push(Moved {
                        parents: old.parent_ids().to_vec(),
                        tree: old.tree_ids().clone(),
                        change: ChangeIdHex::of(old.change_id()),
                        old: old.id().clone(),
                        new: new.id().clone(),
                        conflicted: new.has_conflict(),
                    });
                },
            )
            .await?;
        let dependents = dependents_of(tx.repo().store(), &changed, &moved, op_id).await?;
        if !tx.repo().has_changes() {
            return Ok(None);
        }
        let mut meta = meta.clone();
        if let Some(undo) = &mut meta.undo {
            undo.dependents.clone_from(&dependents);
        }
        self.repo = meta.commit(tx).await?;
        Ok(Some(Reverted {
            op_id: OperationIdHex::of(self.repo.op_id()),
            dependents,
        }))
    }

    /// Snapshots the working copy, then restores the view of the head
    /// operation's parent and checks the restored working-copy commit out on
    /// disk.
    ///
    /// As with `jj undo`, the snapshot comes first, so edits made since the
    /// last snapshot are recorded before the checkout replaces them; if there
    /// were any, the undo undoes that snapshot and the edits stay reachable in
    /// the operation log. This is "restore to parent operation" only: unlike
    /// `jj undo` it does not skip over earlier undos, refuse operations from
    /// other workspaces, or reset git `HEAD` in colocated repos; the daemon
    /// reverts one operation with [`Repo::revert_operation`] instead.
    ///
    /// The undo operation is recorded before the checkout. If the checkout
    /// fails, the operation stands and the working copy is stale until it is
    /// updated.
    #[tracing::instrument(skip_all, fields(repo = %self.workspace_root().display()))]
    pub async fn undo_last(&mut self) -> Result<UndoOutcome, UndoError> {
        let outcome = self
            .undo_last_unlogged()
            .await
            .inspect_err(|error| crate::log_failure!(error))?;
        tracing::info!(op_id = %outcome.new_op, "operation undone");
        Ok(outcome)
    }

    async fn undo_last_unlogged(&mut self) -> Result<UndoOutcome, UndoError> {
        let snapshot = self.snapshot_unlogged("snapshot working copy").await?;
        let snapshotted = snapshot.changed.then_some(snapshot.op_id);

        let target = self.repo.operation().clone();
        let mut parents = target.parents().await?;
        let parent = match parents.len() {
            0 => return Err(UndoError::RootOperation),
            1 => parents.remove(0),
            _ => return Err(UndoError::MergeOperation),
        };
        let old_wc_commit = self.wc_commit()?;

        let restored = parent.view().await?;
        let workspace_name = self.workspace.workspace_name();
        if restored.get_wc_commit_id(workspace_name).is_none() {
            return Err(UndoError::WorkspaceNotInRestoredView(
                workspace_name.as_str().to_owned(),
            ));
        }
        let mut tx = self.repo.start_transaction();
        tx.set_workspace_name(self.workspace.workspace_name());
        let new_view = restore_view(restored.store_view(), tx.base_repo().view().store_view());
        tx.repo_mut().set_view(new_view);
        let meta = OpMeta::new(
            OpKind::Undo,
            format!("{UNDO_OP_DESC_PREFIX}{}", parent.id().hex()),
        );
        let new_repo = meta.commit(tx).await?;
        self.repo = new_repo;

        // Always check out, as jj-cli does: even when the working-copy commit is
        // unchanged this records the new operation in the working-copy state,
        // so the next snapshot does not see a stale working copy.
        let new_wc_commit = self.wc_commit()?;
        self.workspace
            .check_out(
                self.repo.op_id().clone(),
                Some(&old_wc_commit.tree()),
                &new_wc_commit,
            )
            .await?;

        Ok(UndoOutcome {
            snapshotted,
            undone: OperationIdHex::of(target.id()),
            restored_to: OperationIdHex::of(parent.id()),
            new_op: OperationIdHex::of(self.repo.op_id()),
        })
    }
}

/// The changes among `moved` that were built on what `changed` took back:
/// not changes `changed` wrote, not empty, each with the nearest change it
/// wrote below it, parents first. More than [`MAX_DEPENDENTS`] refuses.
async fn dependents_of(
    store: &Arc<jj_lib::store::Store>,
    changed: &Changed,
    moved: &[Moved],
    op_id: &OperationIdHex,
) -> Result<Vec<UndoneDependent>, UndoError> {
    let written: HashSet<ChangeIdHex> = changed.changes.values().cloned().collect();
    let mut below_of: HashMap<CommitId, ChangeIdHex> = HashMap::new();
    let mut seen: HashSet<ChangeIdHex> = HashSet::new();
    let mut dependents = Vec::new();
    for moved in moved {
        if written.contains(&moved.change) {
            continue;
        }
        let Some(first) = moved.parents.first() else {
            continue;
        };
        let below = changed
            .changes
            .get(first)
            .cloned()
            .or_else(|| {
                moved
                    .parents
                    .iter()
                    .find_map(|parent| below_of.get(parent).cloned())
            })
            .or_else(|| {
                moved
                    .parents
                    .iter()
                    .find_map(|parent| changed.changes.get(parent).cloned())
            });
        let Some(below) = below else {
            tracing::debug!(
                commit_id = %moved.old.hex(),
                "a rebased commit names no change the operation wrote below it"
            );
            continue;
        };
        // An empty change moves with no mark, but a change above it still
        // names this one as the nearest written change below.
        below_of.insert(moved.old.clone(), below.clone());
        if moved.parents.len() == 1 {
            let parent = store.get_commit_async(first).await?;
            if parent.tree_ids() == &moved.tree {
                continue;
            }
        }
        // A divergent change can move twice; the record is one row per
        // change.
        if !seen.insert(moved.change.clone()) {
            continue;
        }
        dependents.push(UndoneDependent {
            change: moved.change.to_string(),
            below: below.to_string(),
            from: CommitIdHex::of(&moved.old).to_string(),
            to: CommitIdHex::of(&moved.new).to_string(),
            conflicted: moved.conflicted,
        });
        if dependents.len() > MAX_DEPENDENTS {
            return Err(UndoError::NotUndoable {
                op: op_id.clone(),
                why: "it would rebase more than 256 changes built on it",
            });
        }
    }
    Ok(dependents)
}

/// The operations, among `repo`'s head and its ancestors that ended at or
/// after `not_before`, whose `reef.undo` attribute names one of `ids`: the
/// record ids the daemon wrote pending and confirms at start (R3.26). The
/// walk
/// goes newest first and stops at the first operation older than
/// `not_before`, as `find_transitions` does.
pub async fn find_undos(
    repo: &ReadonlyRepo,
    ids: &BTreeSet<String>,
    not_before: std::time::SystemTime,
) -> Result<HashMap<String, (OperationIdHex, UndoAttr)>, UndoError> {
    let mut found = HashMap::new();
    if ids.is_empty() {
        return Ok(found);
    }
    let mut ops = std::pin::pin!(jj_lib::op_walk::walk_ancestors(std::slice::from_ref(
        repo.operation()
    )));
    while let Some(op) = ops.next().await {
        let entry = entry(&op?);
        if entry.end < not_before {
            break;
        }
        let attr = entry
            .attributes
            .get(ATTR_UNDO)
            .and_then(|value| UndoAttr::decode(value));
        if let Some(attr) = attr
            && let Some(id) = &attr.id
            && ids.contains(id)
        {
            found.insert(id.clone(), (entry.id.clone(), attr));
        }
        if found.len() == ids.len() {
            break;
        }
    }
    Ok(found)
}

/// jj-cli's `view_with_desired_portions_restored` with its default of
/// restoring both the repo and remote-tracking portions: heads, bookmarks,
/// tags, remote views, and working-copy commits come from `restored`; git refs
/// and git `HEAD` stay as they are in `current`.
fn restore_view(restored: &View, current: &View) -> View {
    View {
        head_ids: restored.head_ids.clone(),
        local_bookmarks: restored.local_bookmarks.clone(),
        local_tags: restored.local_tags.clone(),
        remote_views: restored.remote_views.clone(),
        git_refs: current.git_refs.clone(),
        git_heads: current.git_heads.clone(),
        wc_commit_ids: restored.wc_commit_ids.clone(),
    }
}
