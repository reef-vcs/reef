//! Reverting commits of a destination (R3.47): one new change on the
//! destination's head whose tree takes the commits' edits out, newest
//! first, by the three-way merge jj's own revert does. [`plan`] checks and
//! computes it; [`Repo::revert_on`] writes it.

use std::collections::HashSet;

use futures::StreamExt as _;
use jj_lib::backend::{BackendError, CommitId};
use jj_lib::commit::Commit;
use jj_lib::index::IndexError;
use jj_lib::merge::Merge;
use jj_lib::merged_tree::MergedTree;
use jj_lib::object_id::ObjectId as _;
use jj_lib::ref_name::RefName;
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use jj_lib::transaction::TransactionCommitError;

use super::oplog::OpMeta;
use super::repo::{ChangeIdHex, CommitIdHex, OperationIdHex, Repo};
use super::revset::{RevisionError, renamed_commit};
use super::rewrite::{RewriteError, normalize_description};
use crate::error::{Classify, ErrorKind, classify_by_source};

/// The most commits one revert names.
pub const MAX_COMMITS: usize = 32;

/// The most commits of the destination's first-parent history a revert
/// walks looking for the commits it names.
pub const MAX_WALK: usize = 10_000;

/// The most conflicted paths [`RevertError::Conflicted`] names.
pub const MAX_CONFLICT_PATHS: usize = 20;

/// Why a revert writes nothing.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RevertError {
    /// No commit was named.
    #[error("name at least one commit to revert")]
    NoCommits,
    /// More than [`MAX_COMMITS`] commits were named.
    #[error("{0} commits named; a revert takes at most {MAX_COMMITS}")]
    TooMany(usize),
    /// A commit named is not a full commit id in lowercase hex, or is named
    /// twice.
    #[error("{0:?} is not a full commit id, or is named twice")]
    InvalidCommit(String),
    /// The destination is not a local bookmark with one target.
    #[error("{0:?} is not a local bookmark with one commit")]
    Destination(String),
    /// No destination was named and the repository has no `trunk()`.
    #[error("the repository has no trunk() bookmark to revert on")]
    NoDestination,
    /// The destination's head is not the commit the caller saw.
    #[error("the destination is at {head}, not the expected {expected}")]
    Moved {
        /// What the caller saw.
        expected: CommitIdHex,
        /// Where the destination is now.
        head: CommitIdHex,
    },
    /// A commit is not on the destination's first-parent history, or is
    /// older than the [`MAX_WALK`] commits walked (`walked_out`).
    #[error("commit {commit} is not on the destination's first-parent history{}", if *walked_out { " within the newest 10,000 commits" } else { "" })]
    NotOnDestination {
        /// The first commit not found.
        commit: CommitIdHex,
        /// The walk stopped at [`MAX_WALK`] commits before reaching it.
        walked_out: bool,
    },
    /// The reversing tree conflicts: later commits edited the same lines.
    #[error("the revert conflicts in {total} paths")]
    Conflicted {
        /// The first [`MAX_CONFLICT_PATHS`] conflicted paths, sorted.
        paths: Vec<String>,
        /// Conflicted paths in all.
        total: usize,
    },
    /// The reversing tree is the head's: the destination no longer has
    /// these edits.
    #[error("the destination no longer has these edits; nothing to revert")]
    Empty,
    /// The description could not be used.
    #[error("the description")]
    Description(#[from] RewriteError),
    /// Reading or writing a commit failed.
    #[error("failed to read or write a commit")]
    Backend(#[from] BackendError),
    /// The index could not answer.
    #[error("failed to query the index")]
    Index(#[from] IndexError),
    /// Committing the operation failed.
    #[error("failed to commit the operation")]
    Commit(#[from] TransactionCommitError),
    /// A git commit id names no commit here, or could not be looked up.
    #[error(transparent)]
    Revision(#[from] RevisionError),
}

impl Classify for RevertError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::NoCommits | Self::TooMany(_) | Self::InvalidCommit(_) | Self::Destination(_) => {
                ErrorKind::InvalidArgument
            }
            Self::NoDestination
            | Self::Moved { .. }
            | Self::NotOnDestination { .. }
            | Self::Conflicted { .. }
            | Self::Empty => ErrorKind::Conflict,
            Self::Description(error) => error.kind(),
            Self::Backend(error) => classify_by_source(error),
            Self::Index(error) => classify_by_source(error),
            Self::Commit(error) => classify_by_source(error),
            Self::Revision(error) => error.kind(),
        }
    }
}

/// A revert [`plan`] checked: what [`Repo::revert_on`] writes.
#[derive(Clone, Debug)]
pub struct RevertPlan {
    /// The destination bookmark.
    pub destination: String,
    /// Its head, the new change's one parent.
    pub head: Commit,
    /// The commits reverted, newest first.
    pub commits: Vec<Commit>,
    /// The head's tree with each commit's edits taken out.
    pub tree: MergedTree,
    /// The new change's id, drawn from jj's generator, so a transition can
    /// name the change before it is written.
    pub change_id: ChangeIdHex,
}

impl RevertPlan {
    /// Each commit reverted, newest first, as a description names it.
    pub fn reverted(&self) -> Vec<RevertedCommit> {
        self.commits
            .iter()
            .map(|commit| RevertedCommit {
                commit: CommitIdHex::of(commit.id()),
                change: ChangeIdHex::of(commit.change_id()),
                description: commit.description().to_owned(),
            })
            .collect()
    }
}

/// A commit a revert takes out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RevertedCommit {
    /// The commit.
    pub commit: CommitIdHex,
    /// Its change.
    pub change: ChangeIdHex,
    /// Its description.
    pub description: String,
}

/// A revert written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reverted {
    /// The operation.
    pub op_id: OperationIdHex,
    /// The new commit.
    pub commit_id: CommitIdHex,
}

/// The local bookmark a revert names: `named`, or `trunk()`'s when empty,
/// which must then be local. Whether it exists is [`plan`]'s check.
pub fn destination(repo: &ReadonlyRepo, named: &str) -> Result<String, RevertError> {
    let name = if named.is_empty() {
        super::revset::trunk(repo)
            .ok_or(RevertError::NoDestination)?
            .bookmark
    } else {
        named.to_owned()
    };
    if name.contains('@') {
        return Err(RevertError::Destination(name));
    }
    Ok(name)
}

/// Checks a revert of `wanted` on the local bookmark `destination`, whose
/// head the caller saw at `expected` (a full commit id), and computes its
/// tree. Writes nothing. `change_id` names the change to write; `None`
/// draws a new one.
pub async fn plan(
    repo: &ReadonlyRepo,
    destination: &str,
    expected: &str,
    wanted: &[String],
    change_id: Option<&ChangeIdHex>,
) -> Result<RevertPlan, RevertError> {
    // Before any is looked up, so a long list costs nothing.
    if wanted.len() > MAX_COMMITS {
        return Err(RevertError::TooMany(wanted.len()));
    }
    let mut named = Vec::with_capacity(wanted.len());
    for text in wanted {
        named.push(current_name(repo, text).await?);
    }
    let wanted = parse_commits(repo, &named)?;
    let expected = current_name(repo, expected).await?;
    let expected = CommitIdHex::of(&full_commit_id(repo, &expected)?);
    let target = repo.view().get_local_bookmark(RefName::new(destination));
    let Some(head_id) = target.as_normal() else {
        return Err(RevertError::Destination(destination.to_owned()));
    };
    let head = CommitIdHex::of(head_id);
    if head != expected {
        return Err(RevertError::Moved { expected, head });
    }
    let head = repo.store().get_commit_async(head_id).await?;
    let commits = on_destination(repo, &head, &wanted).await?;
    let tree = reversed_tree(repo, &head, &commits).await?;
    let change_id = match change_id {
        Some(id) => id.clone(),
        None => ChangeIdHex::of(
            &repo
                .settings()
                .get_rng()
                .new_change_id(repo.store().change_id_length()),
        ),
    };
    Ok(RevertPlan {
        destination: destination.to_owned(),
        head,
        commits,
        tree,
        change_id,
    })
}

/// `text`, or what its commit is called now when it is an old git commit id.
async fn current_name(repo: &ReadonlyRepo, text: &str) -> Result<String, RevertError> {
    let now = renamed_commit(repo, text).await?;
    Ok(now.map_or_else(|| text.to_owned(), |now| now.as_str().to_owned()))
}

/// `texts` as commit ids: 1 to [`MAX_COMMITS`], each a full id, none twice.
fn parse_commits(repo: &ReadonlyRepo, texts: &[String]) -> Result<Vec<CommitId>, RevertError> {
    if texts.is_empty() {
        return Err(RevertError::NoCommits);
    }
    if texts.len() > MAX_COMMITS {
        return Err(RevertError::TooMany(texts.len()));
    }
    let mut seen = HashSet::with_capacity(texts.len());
    texts
        .iter()
        .map(|text| {
            let id = full_commit_id(repo, text)?;
            if !seen.insert(id.clone()) {
                return Err(RevertError::InvalidCommit(text.clone()));
            }
            Ok(id)
        })
        .collect()
}

/// `text` as a full commit id in lowercase hex.
fn full_commit_id(repo: &ReadonlyRepo, text: &str) -> Result<CommitId, RevertError> {
    CommitId::try_from_hex(text)
        .filter(|id| id.as_bytes().len() == repo.store().commit_id_length() && id.hex() == text)
        .ok_or_else(|| RevertError::InvalidCommit(text.to_owned()))
}

/// The commits of `wanted` ordered newest first by their place on `head`'s
/// first-parent history, walking at most [`MAX_WALK`] commits; the first
/// one not found is [`RevertError::NotOnDestination`]. A merge commit on
/// the path is allowed ([`reversed_tree`] takes its first parent as its
/// base).
pub async fn on_destination(
    repo: &ReadonlyRepo,
    head: &Commit,
    wanted: &[CommitId],
) -> Result<Vec<Commit>, RevertError> {
    // An id the repository lacks, or one off the head's history, is refused
    // without walking: only an ancestor can be on the first-parent path.
    let index = repo.index();
    for id in wanted {
        if !index.has_id(id).await? || !index.is_ancestor(id, head.id()).await? {
            return Err(RevertError::NotOnDestination {
                commit: CommitIdHex::of(id),
                walked_out: false,
            });
        }
    }
    let mut left: HashSet<&CommitId> = wanted.iter().collect();
    let mut found = Vec::with_capacity(wanted.len());
    let root = repo.store().root_commit_id().clone();
    let mut at = head.clone();
    let mut walked = 0;
    let walked_out = loop {
        if left.remove(at.id()) {
            found.push(at.clone());
            if left.is_empty() {
                return Ok(found);
            }
        }
        // A side branch's commit is an ancestor too: once no wanted commit
        // is under `at`, none is further down the path.
        let mut under = false;
        for id in &left {
            if index.is_ancestor(id, at.id()).await? {
                under = true;
                break;
            }
        }
        if !under {
            break false;
        }
        walked += 1;
        if walked >= MAX_WALK {
            break true;
        }
        match at.parent_ids().first() {
            Some(parent) if *parent != root => {
                at = repo.store().get_commit_async(parent).await?;
            }
            _ => break false,
        }
    };
    let missing = wanted
        .iter()
        .find(|id| left.contains(id))
        .map_or_else(|| CommitIdHex::of(head.id()), CommitIdHex::of);
    Err(RevertError::NotOnDestination {
        commit: missing,
        walked_out,
    })
}

/// `head`'s tree with each of `commits` (newest first) taken out: the tree
/// so far merged with the commit's first parent's tree over the commit's
/// own, as jj's revert does for a commit with one parent. For a merge on
/// the first-parent path, the base is its first parent's tree, as `git
/// revert -m 1` takes it: what the merge brought onto the destination, its
/// side branch with it, comes out. [`RevertError::Conflicted`] names the
/// conflicted paths; a tree equal to the head's is [`RevertError::Empty`].
pub async fn reversed_tree(
    repo: &ReadonlyRepo,
    head: &Commit,
    commits: &[Commit],
) -> Result<MergedTree, RevertError> {
    let mut tree = head.tree();
    for commit in commits {
        let base = match commit.parent_ids().first() {
            Some(parent) => repo.store().get_commit_async(parent).await?.tree(),
            None => repo.store().empty_merged_tree(),
        };
        tree = MergedTree::merge(Merge::from_vec(vec![
            (tree, format!("{} (destination)", head.conflict_label())),
            (
                commit.tree(),
                format!("{} (reverted)", commit.conflict_label()),
            ),
            (base, format!("first parent of {}", commit.conflict_label())),
        ]))
        .await?;
    }
    if tree.has_conflict() {
        let mut paths = Vec::new();
        let mut stream = tree.conflicts();
        while let Some((path, _)) = stream.next().await {
            paths.push(path.as_internal_file_string().to_owned());
        }
        paths.sort();
        let total = paths.len();
        paths.truncate(MAX_CONFLICT_PATHS);
        return Err(RevertError::Conflicted { paths, total });
    }
    if tree.tree_ids() == head.tree_ids() {
        return Err(RevertError::Empty);
    }
    Ok(tree)
}

impl Repo {
    /// Writes `plan`'s change: one parent, the destination's head; its
    /// tree; `description`; the plan's change id; author and committer from
    /// the repository's settings. One operation recorded with `meta`, which
    /// this [`Repo`] adopts; each of `meta.transitions` with no commit names
    /// the new one. Moves no bookmark and no working copy.
    pub async fn revert_on(
        &mut self,
        plan: &RevertPlan,
        description: &str,
        meta: &OpMeta,
    ) -> Result<Reverted, RevertError> {
        let description = normalize_description(description)?;
        let mut tx = self.repo.start_transaction();
        let new = tx
            .repo_mut()
            .new_commit(vec![plan.head.id().clone()], plan.tree.clone())
            .set_change_id(plan.change_id.to_id())
            .set_description(description)
            .write()
            .await?;
        let commit_id = CommitIdHex::of(new.id());
        let mut meta = meta.clone();
        for transition in &mut meta.transitions {
            if transition.commit.is_empty() {
                commit_id.as_str().clone_into(&mut transition.commit);
            }
        }
        self.repo = meta.commit(tx).await?;
        Ok(Reverted {
            op_id: OperationIdHex::of(self.repo.op_id()),
            commit_id,
        })
    }
}
