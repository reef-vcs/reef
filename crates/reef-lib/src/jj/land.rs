//! Landing a change on a local bookmark (R3.13, ADR 0064).
//!
//! [`preview`] answers, writing nothing the view keeps, what landing a
//! change's commit on a bookmark's head would do: a fast-forward when the
//! head is the commit's only parent, else a rebase onto the head, which
//! either merges cleanly ("commutes") or conflicts, and the paths both the
//! change and the destination changed since the change's parents (the
//! overlap). [`Repo::land`] does it in one operation: the rebase and its
//! descendants, a new empty working-copy commit for every workspace on the
//! landed commit (so a later snapshot there cannot move the bookmark past
//! the gate), the bookmark set to the landed commit, and the landing's
//! lifecycle transitions in [`OpMeta::transitions`].

use std::collections::BTreeSet;
use std::sync::Arc;

use futures::StreamExt as _;
use jj_lib::backend::{BackendError, CommitId, TreeId};
use jj_lib::commit::Commit;
use jj_lib::index::IndexError;
use jj_lib::matchers::{EverythingMatcher, Matcher, Visit, VisitDirs, VisitFiles};
use jj_lib::merged_tree::MergedTree;
use jj_lib::object_id::ObjectId;
use jj_lib::op_store::RefTarget;
use jj_lib::ref_name::RefName;
use jj_lib::repo::{CheckOutCommitError, MutableRepo};
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use jj_lib::revset::{ResolvedRevsetExpression, RevsetExpression};
use jj_lib::rewrite::{
    CommitRewriter, RebaseOptions, RewriteRefsOptions, merge_commit_trees, rebase_commit,
};
use jj_lib::transaction::TransactionCommitError;

use super::files::RESERVED;
use super::git_export::{self, ExportError, NameFault, NotExportable, PersonFault, Who};
use super::oplog::OpMeta;
use super::repo::{ChangeIdHex, CommitIdHex, OperationIdHex, Repo};
use crate::error::{Classify, ErrorKind, classify_by_source};

/// The most changes a stack has (R3.10): R3.14's largest batch.
pub const MAX_STACK: usize = 32;
/// The most conflicted paths a preview lists.
pub const MAX_CONFLICT_PATHS: usize = 100;
/// The most overlapping paths a preview lists.
pub const MAX_OVERLAP_PATHS: usize = 1_000;
/// The most paths a preview compares on each side before it stops
/// counting the overlap.
pub const MAX_COMPARED_PATHS: usize = 100_000;

/// What to land: a change at the commit it was queued at, on a local
/// bookmark.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LandTarget {
    /// The change.
    pub change: ChangeIdHex,
    /// The commit it was queued at; the only one that may land.
    pub commit: CommitIdHex,
    /// The destination: a local bookmark.
    pub bookmark: String,
}

/// What landing would do, as [`preview`] found it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preview {
    /// The destination's head: the commit the change lands on.
    pub destination: CommitIdHex,
    /// Whether the change is rebased onto it; false for a fast-forward.
    pub rebased: bool,
    /// The landed tree's git id, when it has a single one (no conflict).
    pub landed_tree: Option<String>,
    /// The conflicted paths of the rebased tree, at most
    /// [`MAX_CONFLICT_PATHS`]; empty when the rebase commutes.
    pub conflicts: Vec<String>,
    /// How many conflicted paths there are.
    pub conflicts_total: usize,
    /// Paths both the change and the destination changed since the
    /// change's parents, sorted, at most [`MAX_OVERLAP_PATHS`].
    pub overlap: Vec<String>,
    /// How many there are (a lower bound when a side passed
    /// [`MAX_COMPARED_PATHS`]).
    pub overlap_total: usize,
    /// Whether the rebase leaves the change with nothing to land: the
    /// destination already has its edits (R3.16).
    pub empty: bool,
}

impl Preview {
    /// Whether the rebase conflicts.
    pub fn conflicted(&self) -> bool {
        self.conflicts_total > 0
    }
}

/// What [`Repo::land`] wrote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Landed {
    /// The operation.
    pub op_id: OperationIdHex,
    /// The commit now at the destination: the queued commit for a
    /// fast-forward, its rebase otherwise (same change).
    pub commit: CommitIdHex,
    /// Its git tree id.
    pub tree: Option<String>,
    /// Whether the change was rebased.
    pub rebased: bool,
    /// The jj workspaces given a new working-copy commit on the landed
    /// commit.
    pub new_working_copies: Vec<String>,
}

/// Why a landing cannot be previewed or written.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum LandError {
    /// The bookmark does not exist.
    #[error("no local bookmark {0:?}")]
    DestinationNotFound(String),
    /// The bookmark is conflicted.
    #[error("bookmark {0:?} is conflicted")]
    DestinationConflicted(String),
    /// The bookmark moved since the preview.
    #[error("bookmark {bookmark:?} moved to {actual} since it was read at {expected}")]
    DestinationMoved {
        /// The bookmark.
        bookmark: String,
        /// Where it was.
        expected: CommitIdHex,
        /// Where it is.
        actual: CommitIdHex,
    },
    /// The change's visible commit is not the queued one, or it has
    /// several.
    #[error("change {change} is no longer only at commit {commit}")]
    Amended {
        /// The change.
        change: ChangeIdHex,
        /// The queued commit.
        commit: CommitIdHex,
    },
    /// A parent of the commit is not on the destination.
    #[error("commit {commit}'s parent {parent} is not on the destination")]
    UnlandedParents {
        /// The commit.
        commit: CommitIdHex,
        /// The first parent not on the destination.
        parent: CommitIdHex,
    },
    /// A change below the commit in its chain cannot land (R3.10): it
    /// conflicts with the chain, or would land empty.
    #[error("commit {commit} cannot land: {parent}, a change below it in this chain, does not")]
    ParentExcluded {
        /// The commit.
        commit: CommitIdHex,
        /// The change below it that does not land.
        parent: CommitIdHex,
    },
    /// A stack has more than [`MAX_STACK`] changes (R3.10).
    #[error("the stack has {size} changes; at most {max} land together")]
    StackTooLarge {
        /// Its changes, counted up to one past the bound.
        size: usize,
        /// [`MAX_STACK`].
        max: usize,
    },
    /// The commit itself has conflicts.
    #[error("commit {0} has conflicts")]
    Conflicted(CommitIdHex),
    /// The commit is already on the destination: the bookmark's head is it
    /// or one of its descendants.
    #[error("commit {0} is already on the destination")]
    AlreadyOnDestination(CommitIdHex),
    /// The rebase onto the destination conflicts (at write time).
    #[error("rebasing onto the destination conflicts")]
    RebaseConflicts,
    /// The change would land with nothing in it: the destination, or an
    /// earlier change of the chain, already has its edits (R3.16).
    #[error(
        "change {0} would land empty: the destination, or a change landing before it, already has its edits"
    )]
    Empty(ChangeIdHex),
    /// A landed tree is not the one the batch planned and tested
    /// (R3.14): nothing was written.
    #[error("change {change} would land as tree {actual}, not the planned {planned}")]
    PlanMismatch {
        /// The change.
        change: ChangeIdHex,
        /// The tree the batch planned and tested.
        planned: String,
        /// The tree the landing would write.
        actual: String,
    },
    /// A tree id is not one of this repository's.
    #[error("no tree {0} in the store")]
    NoTree(String),
    /// git cannot hold a commit that would land, so landed history could not leave for git
    /// (R4.16, ADR 0131). Only a Reef-backend repository refuses this.
    #[error("NOT_EXPORTABLE: commit {commit} cannot be written to git: {why}; {remedy}")]
    NotExportable {
        /// The commit at fault.
        commit: CommitIdHex,
        /// What git cannot hold.
        why: Box<NotExportable>,
        /// What to type so that it can.
        remedy: String,
    },
    /// The store failed.
    #[error("read the repository")]
    Backend(#[from] BackendError),
    /// The index failed.
    #[error("read the index")]
    Index(#[from] IndexError),
    /// A workspace could not be given a new working-copy commit.
    #[error("check out a new working-copy commit")]
    CheckOut(#[from] CheckOutCommitError),
    /// The change could not be resolved.
    #[error("resolve the change: {0}")]
    Resolve(String),
    /// The operation could not be written.
    #[error("record the landing")]
    Commit(#[from] TransactionCommitError),
}

impl Classify for LandError {
    fn kind(&self) -> ErrorKind {
        match self {
            LandError::DestinationNotFound(_) => ErrorKind::NotFound,
            LandError::DestinationConflicted(_)
            | LandError::DestinationMoved { .. }
            | LandError::Amended { .. }
            | LandError::UnlandedParents { .. }
            | LandError::ParentExcluded { .. }
            | LandError::StackTooLarge { .. }
            | LandError::Conflicted(_)
            | LandError::AlreadyOnDestination(_)
            | LandError::RebaseConflicts
            | LandError::Empty(_)
            | LandError::NotExportable { .. } => ErrorKind::Conflict,
            LandError::Resolve(_) | LandError::PlanMismatch { .. } | LandError::NoTree(_) => {
                ErrorKind::Internal
            }
            other => classify_by_source(other),
        }
    }
}

/// The commit `bookmark` points at in `repo`.
pub fn destination_head(repo: &ReadonlyRepo, bookmark: &str) -> Result<CommitIdHex, LandError> {
    let target = repo.view().get_local_bookmark(RefName::new(bookmark));
    if target.is_absent() {
        return Err(LandError::DestinationNotFound(bookmark.to_owned()));
    }
    target
        .as_normal()
        .map(CommitIdHex::of)
        .ok_or_else(|| LandError::DestinationConflicted(bookmark.to_owned()))
}

/// The commit `target` names, checked: it is its change's only visible
/// commit and has no conflict, and each parent is an ancestor of
/// `destination` or one of `below`, the commits landing before it (R3.10).
async fn checked_commit(
    repo: &ReadonlyRepo,
    target: &LandTarget,
    destination: &CommitIdHex,
    below: &[CommitId],
) -> Result<Commit, LandError> {
    let amended = || LandError::Amended {
        change: target.change.clone(),
        commit: target.commit.clone(),
    };
    let visible: Vec<CommitId> = repo
        .resolve_change_id(&target.change.to_id())
        .await
        .map_err(|error| LandError::Resolve(error.to_string()))?
        .map(|targets| {
            targets
                .visible_with_offsets()
                .map(|(_, id)| id.clone())
                .collect()
        })
        .unwrap_or_default();
    if visible != [target.commit.to_id()] {
        return Err(amended());
    }
    let commit = repo
        .store()
        .get_commit_async(&target.commit.to_id())
        .await?;
    if commit.has_conflict() {
        return Err(LandError::Conflicted(target.commit.clone()));
    }
    let destination_id = destination.to_id();
    // Rebasing a commit onto itself or a descendant would make a cycle.
    if repo
        .index()
        .is_ancestor(commit.id(), &destination_id)
        .await?
    {
        return Err(LandError::AlreadyOnDestination(target.commit.clone()));
    }
    for parent in commit.parent_ids() {
        if !below.contains(parent) && !repo.index().is_ancestor(parent, &destination_id).await? {
            return Err(LandError::UnlandedParents {
                commit: target.commit.clone(),
                parent: CommitIdHex::of(parent),
            });
        }
    }
    Ok(commit)
}

/// The landing gate's question of `landed`, which is `queued` as it would land: whether git
/// can hold it. A refusal names `queued`, the commit the caller knows, unless an ancestor
/// is at fault.
async fn exportable(
    repo: &ReadonlyRepo,
    landed: &CommitId,
    queued: &CommitIdHex,
) -> Result<(), LandError> {
    match git_export::check_landable(repo, landed).await {
        Ok(()) => Ok(()),
        Err(ExportError::Refused { commit, why }) => {
            let own = from_identity(repo, &commit, &why).await?;
            let commit = if commit.as_str() == landed.hex() {
                queued.clone()
            } else {
                commit
            };
            Err(LandError::NotExportable {
                remedy: remedy(&why, &commit, own),
                commit,
                why: Box::new(why),
            })
        }
        Err(ExportError::Backend(error)) => Err(error.into()),
        Err(ExportError::Index(error)) => Err(error.into()),
        Err(error @ (ExportError::Cache(_) | ExportError::Write(_))) => {
            Err(BackendError::Other(Box::new(error)).into())
        }
    }
}

/// Whether the character git cannot hold is in this repository's own identity, which is the
/// daemon's `[identity]`.
async fn from_identity(
    repo: &ReadonlyRepo,
    commit: &CommitIdHex,
    why: &NotExportable,
) -> Result<bool, LandError> {
    let NotExportable::Person {
        who,
        why: PersonFault::Character(found),
    } = why
    else {
        return Ok(false);
    };
    let commit = repo.store().get_commit_async(&commit.to_id()).await?;
    let person = match who {
        Who::Author => commit.author(),
        Who::Committer => commit.committer(),
    };
    let own = |said: &str, configured: &str| said == configured && said.contains(*found);
    let settings = repo.settings();
    Ok(own(&person.name, settings.user_name()) || own(&person.email, settings.user_email()))
}

/// What to type so that git can hold `commit`, refused for `why`. `own` says the daemon's
/// `[identity]` is at fault.
fn remedy(why: &NotExportable, commit: &CommitIdHex, own: bool) -> String {
    let in_workspace = |command: &str| format!("`reef ws run --change {commit} -- {command}`");
    let drop = format!(
        "`reef proposal withdraw {commit}`, then `reef abandon {commit}`, drops the change"
    );
    match why {
        NotExportable::Conflicted => "resolve them".to_owned(),
        NotExportable::OriginDiffers { .. }
        | NotExportable::TreeDiffers { .. }
        | NotExportable::OtherHash { .. } => format!(
            "`reef describe {commit} -m <text>`, with a description that differs from its own, \
             writes it as a commit of Reef's"
        ),
        NotExportable::Person { .. } if own => format!(
            "that is the daemon's `[identity]`: correct its name and email in the daemon's \
             config.toml, run `reef daemon stop`, then `reef describe {commit} --reset-author`"
        ),
        NotExportable::Person { .. } => format!(
            "`reef describe {commit} --reset-author` writes it again with the daemon's \
             `[identity]`, which must be set, and the time now"
        ),
        NotExportable::NulInMessage => {
            format!("`reef describe {commit} -m <text>` replaces the description")
        }
        // First, since for these the ways below are refused.
        NotExportable::SubmoduleHash { path }
        | NotExportable::Name {
            path,
            submodule: true,
            ..
        } if has_part(path, &RESERVED) => {
            format!("nothing in Reef takes a submodule at that path out of a change; {drop}")
        }
        NotExportable::Name {
            path,
            submodule: false,
            ..
        } if has_part(path, &NEVER_CHECKED_OUT) => {
            format!(
                "no `reef` command can rename it, since no workspace checks that name out; {drop}"
            )
        }
        NotExportable::SubmoduleHash { path }
        | NotExportable::Name {
            path,
            submodule: true,
            ..
        } => format!(
            "a workspace leaves a submodule as it is, so no `reef` command removes it: delete \
             {path:?} from commit {commit} with the `edit_files` tool, which `reef mcp` serves \
             and the API has as `EditFiles`, or {drop}"
        ),
        // A path goes into a command as it is, and this one would reach the terminal.
        NotExportable::Name { path, .. } if path.chars().any(char::is_control) => {
            "its path has a control character, so no command is printed for it: rename or remove \
             it in a workspace of the change"
                .to_owned()
        }
        NotExportable::Name {
            path,
            why: NameFault::DotGit,
            ..
        } => format!(
            "rename it with {}",
            in_workspace(&format!("mv -- {} <new-name>", quoted(path)))
        ),
        NotExportable::Name { path, .. } => format!(
            "remove it with {}",
            in_workspace(&format!("rm -r -- {}", quoted(path)))
        ),
        NotExportable::Git(_) => "Reef knows no way around this".to_owned(),
    }
}

/// The names jj checks out in no workspace, in any case.
const NEVER_CHECKED_OUT: [&str; 2] = [".git", ".jj"];

/// Whether a component of `path` is one of `names`, in any case.
fn has_part(path: &str, names: &[&str]) -> bool {
    path.split('/')
        .any(|part| names.iter().any(|name| part.eq_ignore_ascii_case(name)))
}

/// `path` as one word of a POSIX shell.
fn quoted(path: &str) -> String {
    format!("'{}'", path.replace('\'', r"'\''"))
}

/// The paths that differ from `from` to `to`, at most [`MAX_COMPARED_PATHS`],
/// and whether the walk stopped early.
async fn changed(from: &MergedTree, to: &MergedTree) -> (BTreeSet<String>, bool) {
    let mut stream = from.diff(to, &EverythingMatcher);
    let mut paths = BTreeSet::new();
    while let Some(entry) = stream.next().await {
        if paths.len() >= MAX_COMPARED_PATHS {
            return (paths, true);
        }
        paths.insert(entry.path.as_internal_file_string().to_owned());
    }
    (paths, false)
}

/// The paths whose entries differ between the trees `from` and `to` (git
/// tree ids): R3.15's test of whether a batch left a change's files as it
/// submitted them. `None` when the diff passes [`MAX_COMPARED_PATHS`]. A
/// tree that is missing or cannot be read is an error, never "unchanged".
pub async fn tree_changes(
    repo: &ReadonlyRepo,
    from: &str,
    to: &str,
) -> Result<Option<BTreeSet<String>>, LandError> {
    let from = resolved_tree(repo, from).await?;
    let to = resolved_tree(repo, to).await?;
    let mut stream = from.diff(&to, &EverythingMatcher);
    let mut paths = BTreeSet::new();
    while let Some(entry) = stream.next().await {
        entry.values?;
        if paths.len() >= MAX_COMPARED_PATHS {
            return Ok(None);
        }
        paths.insert(entry.path.as_internal_file_string().to_owned());
    }
    Ok(Some(paths))
}

/// The most paths two versions' own diffs may touch together for
/// [`version_diff`] (R3.48).
pub const MAX_VERSION_PATHS: usize = 10_000;

/// How an earlier version of a change compares with its current commit
/// (R3.48).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VersionDiff {
    /// The earlier commit's tree, in hex.
    pub tree: String,
    /// The paths either commit's own diff touches whose entry before (in
    /// the commit's parents' tree) or after (in its tree) differs between
    /// the two: the change was edited there, or its base moved under it.
    pub edited: BTreeSet<String>,
    /// The paths whose entry differs between the two trees; empty unless
    /// asked for.
    pub differing: BTreeSet<String>,
    /// `differing` stopped at [`MAX_COMPARED_PATHS`]: more differ.
    pub differing_cut: bool,
}

/// Compares `earlier`, a commit a change was proposed at, with `current`,
/// its commit now (R3.48). `None` when `earlier` has no single tree (a
/// conflict), or when the paths both diffs touch pass
/// [`MAX_VERSION_PATHS`]. `differing` asks for the paths that differ
/// between the two trees as well, at most [`MAX_COMPARED_PATHS`]. A commit
/// or tree that cannot be read is an error, never "unchanged".
pub async fn version_diff(
    repo: &ReadonlyRepo,
    earlier: &CommitIdHex,
    current: &CommitIdHex,
    differing: bool,
) -> Result<Option<VersionDiff>, LandError> {
    let old = repo.store().get_commit_async(&earlier.to_id()).await?;
    let new = repo.store().get_commit_async(&current.to_id()).await?;
    let Some(tree) = old.tree_ids().as_resolved().map(ObjectId::hex) else {
        return Ok(None);
    };
    let (old_tree, new_tree) = (old.tree(), new.tree());
    let old_base = old.parent_tree(repo.index()).await?;
    let new_base = new.parent_tree(repo.index()).await?;
    let mut touched = BTreeSet::new();
    for (base, tree) in [(&old_base, &old_tree), (&new_base, &new_tree)] {
        let mut stream = base.diff(tree, &EverythingMatcher);
        while let Some(entry) = stream.next().await {
            entry.values?;
            touched.insert(entry.path);
            if touched.len() > MAX_VERSION_PATHS {
                return Ok(None);
            }
        }
    }
    let same_base = old_base.tree_ids() == new_base.tree_ids();
    let mut edited = BTreeSet::new();
    for path in &touched {
        if old_tree.path_value(path).await? != new_tree.path_value(path).await?
            || (!same_base && old_base.path_value(path).await? != new_base.path_value(path).await?)
        {
            edited.insert(path.as_internal_file_string().to_owned());
        }
    }
    let mut changed = BTreeSet::new();
    let mut differing_cut = false;
    if differing {
        let mut stream = old_tree.diff(&new_tree, &EverythingMatcher);
        while let Some(entry) = stream.next().await {
            entry.values?;
            if changed.len() >= MAX_COMPARED_PATHS {
                differing_cut = true;
                break;
            }
            changed.insert(entry.path.as_internal_file_string().to_owned());
        }
    }
    Ok(Some(VersionDiff {
        tree,
        edited,
        differing: changed,
        differing_cut,
    }))
}

/// Which files [`tree_files`] lists (R3.19): those below one of `dirs`
/// (lowercase paths, `""` for the root; compared ASCII case-insensitively)
/// that `keep` accepts. Directories outside `dirs` are not read.
pub struct TreeFilter<'a> {
    /// The directories to read.
    pub dirs: &'a [String],
    /// Which files to list.
    pub keep: &'a (dyn Fn(&str) -> bool + Send + Sync),
}

impl std::fmt::Debug for TreeFilter<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TreeFilter")
            .field("dirs", &self.dirs)
            .finish()
    }
}

/// Whether `path`, lowercased, is `root` or below it, by whole components.
fn below(path: &str, root: &str) -> bool {
    path.strip_prefix(root)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

impl TreeFilter<'_> {
    /// Whether `dir`, lowercased, holds a target's files or is on the way to
    /// one: the directories `visit` descends into.
    fn contains(&self, dir: &str) -> bool {
        self.dirs
            .iter()
            .any(|target| target.is_empty() || below(dir, target) || below(target, dir))
    }

    /// Whether the file `path`, lowercased, is below a target: what
    /// `matches` accepts. A directory above a target is not under it.
    fn under(&self, path: &str) -> bool {
        self.dirs
            .iter()
            .any(|target| target.is_empty() || below(path, target))
    }
}

impl Matcher for TreeFilter<'_> {
    fn matches(&self, file: &jj_lib::repo_path::RepoPath) -> bool {
        let path = file.as_internal_file_string().to_ascii_lowercase();
        self.under(&path) && (self.keep)(file.as_internal_file_string())
    }

    fn visit(&self, dir: &jj_lib::repo_path::RepoPath) -> Visit {
        if dir.is_root() {
            return Visit::Specific {
                dirs: VisitDirs::All,
                files: VisitFiles::All,
            };
        }
        let path = dir.as_internal_file_string().to_ascii_lowercase();
        if self.contains(&path) {
            Visit::Specific {
                dirs: VisitDirs::All,
                files: VisitFiles::All,
            }
        } else {
            Visit::Nothing
        }
    }
}

/// The files of the tree `hex` (a git tree id) that `filter` accepts, in
/// path order, symlinks not followed; `None` past `max` files. A tree that
/// is missing or cannot be read is an error.
pub async fn tree_files(
    repo: &ReadonlyRepo,
    hex: &str,
    filter: &TreeFilter<'_>,
    max: usize,
) -> Result<Option<Vec<String>>, LandError> {
    let tree = resolved_tree(repo, hex).await?;
    let mut entries = tree.entries_matching(filter);
    let mut files = Vec::new();
    while let Some((path, value)) = entries.next().await {
        value?;
        if files.len() >= max {
            return Ok(None);
        }
        files.push(path.as_internal_file_string().to_owned());
    }
    Ok(Some(files))
}

/// The tree `hex` names in `repo`; [`LandError::NoTree`] when it is not one.
async fn resolved_tree(repo: &ReadonlyRepo, hex: &str) -> Result<MergedTree, LandError> {
    let id = TreeId::try_from_hex(hex).ok_or_else(|| LandError::NoTree(hex.to_owned()))?;
    match repo
        .store()
        .get_tree(jj_lib::repo_path::RepoPathBuf::root(), &id)
        .await
    {
        Ok(_) => {}
        Err(BackendError::ObjectNotFound { .. }) => {
            return Err(LandError::NoTree(hex.to_owned()));
        }
        Err(error) => return Err(error.into()),
    }
    Ok(MergedTree::resolved(repo.store().clone(), id))
}

/// The rebase of `commit` onto `onto` in `mut_repo`, or `commit` itself
/// when `onto` is its only parent.
async fn rebased(
    mut_repo: &mut MutableRepo,
    commit: &Commit,
    onto: &CommitId,
) -> Result<(Commit, bool), LandError> {
    if commit.parent_ids() == std::slice::from_ref(onto) {
        return Ok((commit.clone(), false));
    }
    let new = rebase_commit(mut_repo, commit.clone(), vec![onto.clone()]).await?;
    Ok((new, true))
}

/// What landing `target` on its bookmark's head would do in `repo`; see the
/// module docs. Writes the rebased commit's objects to the store, but no
/// operation.
pub async fn preview(repo: &Arc<ReadonlyRepo>, target: &LandTarget) -> Result<Preview, LandError> {
    preview_above(repo, &[], target).await
}

/// [`preview`] of `target` landing after `below`, the changes of its stack
/// under it in order (R3.10): each of them rebased onto the previous, the
/// first onto the destination's head, then `target` onto the last. A
/// parent of `target` may be one of `below`. A change of `below` that
/// conflicts with the chain or would land empty refuses the preview with
/// [`LandError::ParentExcluded`]: the gate judged it already, so only a
/// destination that moved between the two gets here.
pub async fn preview_above(
    repo: &Arc<ReadonlyRepo>,
    below: &[LandTarget],
    target: &LandTarget,
) -> Result<Preview, LandError> {
    let destination = destination_head(repo, &target.bookmark)?;
    let mut tx = repo.start_transaction();
    let mut tip = repo.store().get_commit_async(&destination.to_id()).await?;
    let mut earlier: Vec<CommitId> = Vec::with_capacity(below.len());
    for member in below {
        let commit = checked_commit(repo, member, &destination, &earlier).await?;
        let (landed, rebased) = rebased(tx.repo_mut(), &commit, tip.id()).await?;
        if landed.has_conflict() || (rebased && landed.tree_ids() == tip.tree_ids()) {
            return Err(LandError::ParentExcluded {
                commit: target.commit.clone(),
                parent: member.commit.clone(),
            });
        }
        earlier.push(commit.id().clone());
        tip = landed;
    }
    let commit = checked_commit(repo, target, &destination, &earlier).await?;
    drop(tx);
    let (preview, landed) = preview_onto(repo, &commit, &tip, destination).await?;
    if !preview.conflicted() && !preview.empty {
        exportable(repo, &landed, &target.commit).await?;
    }
    Ok(preview)
}

/// What landing `commit` on `destination` would do, with none of
/// [`preview`]'s checks: what `EvaluatePolicy` shows a policy as the
/// `landing` input. A commit already in `::destination` lands as it is.
pub async fn preview_commit(
    repo: &Arc<ReadonlyRepo>,
    commit: &CommitIdHex,
    destination: &CommitIdHex,
) -> Result<Preview, LandError> {
    let commit = repo.store().get_commit_async(&commit.to_id()).await?;
    if repo
        .index()
        .is_ancestor(commit.id(), &destination.to_id())
        .await?
    {
        return Ok(Preview {
            destination: destination.clone(),
            rebased: false,
            landed_tree: commit.tree_ids().as_resolved().map(ObjectId::hex),
            conflicts: Vec::new(),
            conflicts_total: 0,
            overlap: Vec::new(),
            overlap_total: 0,
            empty: false,
        });
    }
    let head = repo.store().get_commit_async(&destination.to_id()).await?;
    let (preview, _) = preview_onto(repo, &commit, &head, destination.clone()).await?;
    Ok(preview)
}

/// What landing `commit` on `tip` would do: `tip` is the destination's head
/// `destination`, or the last change of its stack landing before it. Also answers the commit
/// it would land.
async fn preview_onto(
    repo: &Arc<ReadonlyRepo>,
    commit: &Commit,
    tip: &Commit,
    destination: CommitIdHex,
) -> Result<(Preview, CommitId), LandError> {
    let mut tx = repo.start_transaction();
    let (landed, rebased) = rebased(tx.repo_mut(), commit, tip.id()).await?;
    let mut conflicts = Vec::new();
    let mut conflicts_total = 0usize;
    let landed_tree = landed.tree();
    if landed.has_conflict() {
        let mut stream = landed_tree.conflicts();
        while let Some((path, _)) = stream.next().await {
            conflicts_total += 1;
            if conflicts.len() < MAX_CONFLICT_PATHS {
                conflicts.push(path.as_internal_file_string().to_owned());
            }
        }
    }
    let head = tip;
    let empty = rebased && !landed.has_conflict() && landed.tree_ids() == head.tree_ids();
    let (overlap, overlap_total) = if rebased {
        let parents: Vec<Commit> = {
            let mut parents = Vec::new();
            for id in commit.parent_ids() {
                parents.push(repo.store().get_commit_async(id).await?);
            }
            parents
        };
        let base = merge_commit_trees(repo.as_ref(), &parents).await?;
        let (ours, _) = changed(&base, &commit.tree()).await;
        let (theirs, _) = changed(&base, &head.tree()).await;
        let both: Vec<String> = ours.intersection(&theirs).cloned().collect();
        let total = both.len();
        (both.into_iter().take(MAX_OVERLAP_PATHS).collect(), total)
    } else {
        (Vec::new(), 0)
    };
    let preview = Preview {
        destination,
        rebased,
        landed_tree: landed.tree_ids().as_resolved().map(ObjectId::hex),
        conflicts,
        conflicts_total,
        overlap,
        overlap_total,
        empty,
    };
    Ok((preview, landed.id().clone()))
}

/// One change of a chain, as [`preview_chain`] found it (R3.14).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChainMember {
    /// Whether it is in the chain: false when rebasing it onto the earlier
    /// members conflicts, though it merges onto the destination alone, or
    /// when it is [`ChainMember::empty`].
    pub included: bool,
    /// Whether the chain leaves it with nothing to land: the destination
    /// or an earlier member already has its edits (R3.16).
    pub empty: bool,
    /// Whether it is rebased; false only for a first member whose only
    /// parent is the destination's head.
    pub rebased: bool,
    /// The chain's tree with it applied (the destination and every
    /// included member up to it); `None` when excluded.
    pub tree: Option<String>,
    /// The conflicted paths against the chain, when excluded.
    pub conflicts: Vec<String>,
    /// How many there are.
    pub conflicts_total: usize,
    /// Paths it and the destination since its parents, or an earlier
    /// member, both changed; sorted, at most [`MAX_OVERLAP_PATHS`].
    pub overlap: Vec<String>,
    /// How many there are.
    pub overlap_total: usize,
    /// The earlier member, a parent of it, that the chain left out (R3.10):
    /// it is left out too.
    pub parent_excluded: Option<CommitIdHex>,
}

/// A chain of changes rebased one on another onto a bookmark's head, as
/// [`preview_chain`] found it (R3.14).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChainPreview {
    /// The destination's head.
    pub destination: CommitIdHex,
    /// Each target, in order.
    pub members: Vec<ChainMember>,
}

/// What landing `targets` together on their bookmark (all the same) would
/// do: each rebased onto the previous included one, the first onto the
/// bookmark's head. A target that conflicts with the chain is left out and
/// the chain goes on without it, as is one whose parent is a target left
/// out (R3.10). Each target is checked as [`preview`] checks it, a parent
/// being allowed among the earlier targets. Writes objects to the store,
/// but no operation.
pub async fn preview_chain(
    repo: &Arc<ReadonlyRepo>,
    bookmark: &str,
    targets: &[LandTarget],
) -> Result<ChainPreview, LandError> {
    let destination = destination_head(repo, bookmark)?;
    let mut tx = repo.start_transaction();
    let mut tip = repo.store().get_commit_async(&destination.to_id()).await?;
    let mut members = Vec::with_capacity(targets.len());
    let mut earlier: Vec<CommitId> = Vec::with_capacity(targets.len());
    let mut excluded: Vec<CommitId> = Vec::new();
    for target in targets {
        let commit = checked_commit(repo, target, &destination, &earlier).await?;
        earlier.push(commit.id().clone());
        if let Some(parent) = commit
            .parent_ids()
            .iter()
            .find(|parent| excluded.contains(parent))
        {
            excluded.push(commit.id().clone());
            members.push(ChainMember {
                included: false,
                empty: false,
                rebased: true,
                tree: None,
                conflicts: Vec::new(),
                conflicts_total: 0,
                overlap: Vec::new(),
                overlap_total: 0,
                parent_excluded: Some(CommitIdHex::of(parent)),
            });
            continue;
        }
        let rebased = commit.parent_ids() != [tip.id().clone()];
        let landed = if rebased {
            rebase_commit(tx.repo_mut(), commit.clone(), vec![tip.id().clone()]).await?
        } else {
            commit.clone()
        };
        if landed.has_conflict() {
            let (conflicts, conflicts_total) = conflicted_paths(&landed).await;
            excluded.push(commit.id().clone());
            members.push(ChainMember {
                included: false,
                empty: false,
                rebased,
                tree: None,
                conflicts,
                conflicts_total,
                overlap: Vec::new(),
                overlap_total: 0,
                parent_excluded: None,
            });
            continue;
        }
        if rebased && landed.tree_ids() == tip.tree_ids() {
            excluded.push(commit.id().clone());
            members.push(ChainMember {
                included: false,
                empty: true,
                rebased,
                tree: None,
                conflicts: Vec::new(),
                conflicts_total: 0,
                overlap: Vec::new(),
                overlap_total: 0,
                parent_excluded: None,
            });
            continue;
        }
        let (overlap, overlap_total) = if rebased {
            overlap_with(repo, &commit, &tip).await?
        } else {
            (Vec::new(), 0)
        };
        members.push(ChainMember {
            included: true,
            empty: false,
            rebased,
            tree: landed.tree_ids().as_resolved().map(ObjectId::hex),
            conflicts: Vec::new(),
            conflicts_total: 0,
            overlap,
            overlap_total,
            parent_excluded: None,
        });
        tip = landed;
    }
    Ok(ChainPreview {
        destination,
        members,
    })
}

/// The conflicted paths of `commit`, at most [`MAX_CONFLICT_PATHS`], and
/// how many there are.
async fn conflicted_paths(commit: &Commit) -> (Vec<String>, usize) {
    let mut conflicts = Vec::new();
    let mut total = 0usize;
    let mut stream = commit.tree().conflicts();
    while let Some((path, _)) = stream.next().await {
        total += 1;
        if conflicts.len() < MAX_CONFLICT_PATHS {
            conflicts.push(path.as_internal_file_string().to_owned());
        }
    }
    (conflicts, total)
}

/// The paths both `commit` (against its parents) and `onto` (against the
/// same parents) changed.
async fn overlap_with(
    repo: &Arc<ReadonlyRepo>,
    commit: &Commit,
    onto: &Commit,
) -> Result<(Vec<String>, usize), LandError> {
    let mut parents = Vec::new();
    for id in commit.parent_ids() {
        parents.push(repo.store().get_commit_async(id).await?);
    }
    let base = merge_commit_trees(repo.as_ref(), &parents).await?;
    let (ours, _) = changed(&base, &commit.tree()).await;
    let (theirs, _) = changed(&base, &onto.tree()).await;
    let both: Vec<String> = ours.intersection(&theirs).cloned().collect();
    let total = both.len();
    Ok((both.into_iter().take(MAX_OVERLAP_PATHS).collect(), total))
}

/// A trial commit [`Repo::write_trial`] wrote (R3.14).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trial {
    /// The operation.
    pub op_id: OperationIdHex,
    /// The commit.
    pub commit: CommitIdHex,
    /// Its change, a new one.
    pub change: ChangeIdHex,
}

/// One change of a [`LandPlan`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedMember {
    /// The change at its queued commit.
    pub target: LandTarget,
    /// The tree it must land as, when a batch planned and tested one.
    pub tree: Option<String>,
    /// How the landed history projection summarizes its description
    /// (R3.16); `None` keeps the description as written.
    pub summary: Option<Summary>,
}

/// What [`super::projection::summarize`] is given for one landed change
/// (R3.16): the trailer keys to remove besides `Reef-*`, and the trailers
/// to append, in order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    /// Keys removed from the change's trailer block besides `Reef-*`.
    pub strip: Vec<String>,
    /// `(key, value)` pairs appended.
    pub trailers: Vec<(String, String)>,
}

impl Summary {
    /// `description` summarized.
    pub fn apply(&self, description: &str) -> String {
        let strip: Vec<&str> = self.strip.iter().map(String::as_str).collect();
        let trailers: Vec<(&str, String)> = self
            .trailers
            .iter()
            .map(|(key, value)| (key.as_str(), value.clone()))
            .collect();
        super::projection::summarize(description, &strip, &trailers)
    }
}

/// What [`Repo::land_chain`] lands: changes in order, each rebased onto
/// the previous, the first onto `destination`, which `bookmark` must still
/// point at, and the trial commits to abandon in the same operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LandPlan {
    /// The destination bookmark.
    pub bookmark: String,
    /// Its head when the plan was judged.
    pub destination: CommitIdHex,
    /// The changes, in order.
    pub members: Vec<PlannedMember>,
    /// Trial commits to abandon, if still visible.
    pub trials: Vec<CommitIdHex>,
}

/// One landed change of [`LandedChain`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LandedMember {
    /// The commit it landed as.
    pub commit: CommitIdHex,
    /// Its git tree id.
    pub tree: Option<String>,
    /// Whether it was rebased.
    pub rebased: bool,
    /// Whether its description was rewritten (R3.16).
    pub summarized: bool,
}

/// What [`Repo::land_chain`] wrote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LandedChain {
    /// The operation.
    pub op_id: OperationIdHex,
    /// Each member, in order.
    pub members: Vec<LandedMember>,
    /// The jj workspaces given a new working-copy commit on a landed one.
    pub new_working_copies: Vec<String>,
}

/// Whether `commit` is its change's visible commit in `repo`.
async fn visible(repo: &ReadonlyRepo, commit: &Commit) -> Result<bool, LandError> {
    Ok(repo
        .resolve_change_id(commit.change_id())
        .await
        .map_err(|error| LandError::Resolve(error.to_string()))?
        .is_some_and(|targets| {
            targets
                .visible_with_offsets()
                .any(|(_, id)| id == commit.id())
        }))
}

/// `commit`'s change when the commit is that change's visible commit in
/// `repo` (R3.14); `None` otherwise, or for one the store does not have.
pub async fn visible_change(
    repo: &ReadonlyRepo,
    commit: &CommitIdHex,
) -> Result<Option<ChangeIdHex>, LandError> {
    match repo.store().get_commit_async(&commit.to_id()).await {
        Ok(commit) => Ok(visible(repo, &commit)
            .await?
            .then(|| ChangeIdHex::of(commit.change_id()))),
        Err(BackendError::ObjectNotFound { .. }) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// The parents of `commit` (R3.10: a batch groups queued changes by them);
/// `None` for a commit the store does not have.
pub async fn parents(
    repo: &ReadonlyRepo,
    commit: &CommitIdHex,
) -> Result<Option<Vec<CommitIdHex>>, LandError> {
    match repo.store().get_commit_async(&commit.to_id()).await {
        Ok(commit) => Ok(Some(
            commit.parent_ids().iter().map(CommitIdHex::of).collect(),
        )),
        Err(BackendError::ObjectNotFound { .. }) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// One change of a stack (R3.10), as [`stack`] found it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StackMember {
    /// The change.
    pub change: ChangeIdHex,
    /// Its visible commit.
    pub commit: CommitIdHex,
    /// Its commit's parents.
    pub parents: Vec<CommitIdHex>,
    /// Its tree's git id, when it has a single one.
    pub tree: Option<String>,
}

/// The stack of `head` onto `destination` (R3.10): `head` and every
/// ancestor not in `::destination`, parents first. Its dependency edges are
/// jj's parent edges, so nothing but the graph says what a stack is. Empty
/// when `head` is already on the destination; refused past [`MAX_STACK`].
pub async fn stack(
    repo: &ReadonlyRepo,
    head: &CommitIdHex,
    destination: &CommitIdHex,
) -> Result<Vec<StackMember>, LandError> {
    let expression = ResolvedRevsetExpression::commits(vec![destination.to_id()])
        .range(&ResolvedRevsetExpression::commits(vec![head.to_id()]));
    let revset = expression
        .evaluate(repo)
        .map_err(|error| LandError::Resolve(error.to_string()))?;
    let mut stream = revset.stream();
    let mut members = Vec::new();
    while let Some(id) = stream.next().await {
        let id = id.map_err(|error| LandError::Resolve(error.to_string()))?;
        if members.len() == MAX_STACK {
            return Err(LandError::StackTooLarge {
                size: MAX_STACK + 1,
                max: MAX_STACK,
            });
        }
        let commit = repo.store().get_commit_async(&id).await?;
        members.push(StackMember {
            change: ChangeIdHex::of(commit.change_id()),
            commit: CommitIdHex::of(&id),
            parents: commit.parent_ids().iter().map(CommitIdHex::of).collect(),
            tree: commit.tree_ids().as_resolved().map(ObjectId::hex),
        });
    }
    members.reverse();
    Ok(members)
}

impl Repo {
    /// Writes a trial commit for a batch (R3.14): a new change on
    /// `destination` whose tree is `tree`, described `description`, in one
    /// operation recorded with `meta`.
    pub async fn write_trial(
        &mut self,
        destination: &CommitIdHex,
        tree: &str,
        description: &str,
        meta: &OpMeta,
    ) -> Result<Trial, LandError> {
        let repo = self.readonly();
        let parent = repo.store().get_commit_async(&destination.to_id()).await?;
        let tree_id =
            TreeId::try_from_hex(tree).ok_or_else(|| LandError::NoTree(tree.to_owned()))?;
        match repo
            .store()
            .get_tree(jj_lib::repo_path::RepoPathBuf::root(), &tree_id)
            .await
        {
            Ok(_) => {}
            Err(BackendError::ObjectNotFound { .. }) => {
                return Err(LandError::NoTree(tree.to_owned()));
            }
            Err(error) => return Err(error.into()),
        }
        let mut tx = repo.start_transaction();
        let commit = tx
            .repo_mut()
            .new_commit(
                vec![parent.id().clone()],
                MergedTree::resolved(repo.store().clone(), tree_id),
            )
            .set_description(description)
            .write()
            .await?;
        self.repo = meta.commit(tx).await?;
        Ok(Trial {
            op_id: OperationIdHex::of(self.repo.op_id()),
            commit: CommitIdHex::of(commit.id()),
            change: ChangeIdHex::of(commit.change_id()),
        })
    }

    /// Abandons those of `trials` still visible (R3.14), in one operation
    /// recorded with `meta`; `None` when none was.
    pub async fn end_trials(
        &mut self,
        trials: &[CommitIdHex],
        meta: &OpMeta,
    ) -> Result<Option<OperationIdHex>, LandError> {
        let repo = self.readonly();
        let mut tx = repo.start_transaction();
        if !abandon_visible(&repo, tx.repo_mut(), trials).await? {
            return Ok(None);
        }
        self.repo = meta.commit(tx).await?;
        Ok(Some(OperationIdHex::of(self.repo.op_id())))
    }

    /// Lands `target` on its bookmark, which must still point at
    /// `destination`, in one operation recorded with `meta`, which this
    /// [`Repo`] adopts. Each of `meta.transitions` with no commit names the
    /// landed one. The caller refreshes first and has previewed.
    pub async fn land(
        &mut self,
        target: &LandTarget,
        destination: &CommitIdHex,
        meta: &OpMeta,
    ) -> Result<Landed, LandError> {
        let plan = LandPlan {
            bookmark: target.bookmark.clone(),
            destination: destination.clone(),
            members: vec![PlannedMember {
                target: target.clone(),
                tree: None,
                summary: None,
            }],
            trials: Vec::new(),
        };
        let landed = self.land_chain(&plan, meta).await?;
        let member = landed
            .members
            .into_iter()
            .next()
            .ok_or_else(|| LandError::Resolve("nothing landed".to_owned()))?;
        Ok(Landed {
            op_id: landed.op_id,
            commit: member.commit,
            tree: member.tree,
            rebased: member.rebased,
            new_working_copies: landed.new_working_copies,
        })
    }

    /// Lands `plan` in one operation recorded with `meta`, which this
    /// [`Repo`] adopts (R3.13, R3.14, R3.16): each change rebased onto the
    /// previous (the first onto the destination's head; none for a
    /// fast-forward) and its description summarized when the plan says so, in
    /// one new commit with the same change id, refused when it would land
    /// empty and unless each lands as its planned tree, every
    /// jj workspace on a landed commit given a new empty working-copy commit
    /// on it, the plan's trial commits abandoned, and the bookmark set to
    /// the last landed commit. Each of `meta.transitions` with no commit
    /// names its change's landed commit. The caller refreshes first.
    #[tracing::instrument(skip_all, fields(repo = %self.workspace_root().display(), members_count = plan.members.len()))]
    pub async fn land_chain(
        &mut self,
        plan: &LandPlan,
        meta: &OpMeta,
    ) -> Result<LandedChain, LandError> {
        let repo = self.readonly();
        let actual = destination_head(&repo, &plan.bookmark)?;
        if actual != plan.destination {
            return Err(LandError::DestinationMoved {
                bookmark: plan.bookmark.clone(),
                expected: plan.destination.clone(),
                actual,
            });
        }
        let mut tx = repo.start_transaction();
        let mut tip = repo
            .store()
            .get_commit_async(&plan.destination.to_id())
            .await?;
        let mut pairs: Vec<(Commit, Commit, bool, bool)> = Vec::with_capacity(plan.members.len());
        let mut earlier: Vec<CommitId> = Vec::with_capacity(plan.members.len());
        for member in &plan.members {
            let commit = checked_commit(&repo, &member.target, &plan.destination, &earlier).await?;
            earlier.push(commit.id().clone());
            let (landed, rebased, summarized) =
                project(tx.repo_mut(), &commit, &tip, member.summary.as_ref()).await?;
            let tree = landed.tree_ids().as_resolved().map(ObjectId::hex);
            if let Some(planned) = &member.tree
                && tree.as_ref() != Some(planned)
            {
                return Err(LandError::PlanMismatch {
                    change: member.target.change.clone(),
                    planned: planned.clone(),
                    actual: tree.unwrap_or_default(),
                });
            }
            exportable(&repo, landed.id(), &member.target.commit).await?;
            tip = landed.clone();
            pairs.push((commit, landed, rebased, summarized));
        }
        let Some((_, last, _, _)) = pairs.last().cloned() else {
            return Err(LandError::Resolve("nothing to land".to_owned()));
        };
        let abandoned = abandon_visible(&repo, tx.repo_mut(), &plan.trials).await?;
        if !abandoned
            && pairs
                .iter()
                .any(|(commit, landed, _, _)| commit.id() != landed.id())
        {
            tx.repo_mut().rebase_descendants().await?;
        }
        let mut new_working_copies = Vec::new();
        for (commit, landed, _, _) in &pairs {
            let on_landed: Vec<_> = tx
                .repo()
                .view()
                .wc_commit_ids()
                .iter()
                .filter(|(_, id)| *id == landed.id() || *id == commit.id())
                .map(|(name, _)| name.clone())
                .collect();
            for name in on_landed {
                new_working_copies.push(name.as_str().to_owned());
                tx.repo_mut().check_out(name, landed).await?;
            }
        }
        tx.repo_mut().set_local_bookmark_target(
            RefName::new(&plan.bookmark),
            RefTarget::normal(last.id().clone()),
        );
        let mut meta = meta.clone();
        for transition in &mut meta.transitions {
            if !transition.commit.is_empty() {
                continue;
            }
            let landed = plan
                .members
                .iter()
                .zip(&pairs)
                .find(|(member, _)| member.target.change.as_str() == transition.change)
                .or_else(|| (plan.members.len() == 1).then(|| (&plan.members[0], &pairs[0])));
            if let Some((_, (_, landed, _, _))) = landed {
                CommitIdHex::of(landed.id())
                    .as_str()
                    .clone_into(&mut transition.commit);
            }
        }
        self.repo = meta.commit(tx).await?;
        Ok(LandedChain {
            op_id: OperationIdHex::of(self.repo.op_id()),
            members: pairs
                .iter()
                .map(|(_, landed, rebased, summarized)| LandedMember {
                    commit: CommitIdHex::of(landed.id()),
                    tree: landed.tree_ids().as_resolved().map(ObjectId::hex),
                    rebased: *rebased,
                    summarized: *summarized,
                })
                .collect(),
            new_working_copies,
        })
    }
}

/// `commit` as it lands on `tip` (R3.13, R3.16): rebased onto it unless
/// `tip` is its only parent, with its description summarized when
/// `summary` says so, in one rewrite (none for an unchanged
/// fast-forward); whether it was rebased, and whether its description
/// changed. Refused when the rebase conflicts or leaves it empty.
async fn project(
    mut_repo: &mut MutableRepo,
    commit: &Commit,
    tip: &Commit,
    summary: Option<&Summary>,
) -> Result<(Commit, bool, bool), LandError> {
    let rebased = commit.parent_ids() != [tip.id().clone()];
    let description = summary.map(|summary| summary.apply(commit.description()));
    let summarized = description
        .as_ref()
        .is_some_and(|description| description != commit.description());
    let landed = match (rebased, description) {
        (false, _) if !summarized => commit.clone(),
        (false, description) => {
            mut_repo
                .rewrite_commit(commit)
                .set_description(description.unwrap_or_default())
                .write()
                .await?
        }
        (true, description) => {
            let builder = CommitRewriter::new(mut_repo, commit.clone(), vec![tip.id().clone()])
                .rebase()
                .await?;
            match description {
                Some(description) if summarized => {
                    builder.set_description(description).write().await?
                }
                _ => builder.write().await?,
            }
        }
    };
    if landed.has_conflict() {
        return Err(LandError::RebaseConflicts);
    }
    if rebased && landed.tree_ids() == tip.tree_ids() {
        return Err(LandError::Empty(ChangeIdHex::of(commit.change_id())));
    }
    Ok((landed, rebased, summarized))
}

/// Records each of `trials` that is still its change's visible commit as
/// abandoned in `mut_repo`, then rebases descendants (deleting bookmarks
/// on them); whether any was.
async fn abandon_visible(
    repo: &ReadonlyRepo,
    mut_repo: &mut MutableRepo,
    trials: &[CommitIdHex],
) -> Result<bool, LandError> {
    let mut any = false;
    for trial in trials {
        let commit = match repo.store().get_commit_async(&trial.to_id()).await {
            Ok(commit) => commit,
            Err(BackendError::ObjectNotFound { .. }) => continue,
            Err(error) => return Err(error.into()),
        };
        if visible(repo, &commit).await? {
            mut_repo.record_abandoned_commit(&commit);
            any = true;
        }
    }
    if any {
        let options = RebaseOptions {
            rewrite_refs: RewriteRefsOptions {
                delete_abandoned_bookmarks: true,
            },
            ..RebaseOptions::default()
        };
        mut_repo
            .rebase_descendants_with_options(&RevsetExpression::none(), &options, |_, _| {})
            .await?;
    }
    Ok(any)
}
