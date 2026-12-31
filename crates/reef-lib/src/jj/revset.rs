//! Revisions and revsets (R2.02, ADR 0030): jj's revset language, parsed
//! and resolved by jj-lib in jj's symbol order, with Reef's four aliases and
//! one addition, change id prefixes in hex.
//!
//! jj resolves a symbol as a tag, then a local bookmark, then a commit id
//! prefix in hex, then a change id prefix in reverse hex. Reef's responses
//! spell change ids in hex, so [`HexChangeIds`] resolves a hex symbol as a
//! change id prefix after all of those: hex text is a commit id prefix
//! first. `trunk()`, `immutable_heads()`, `immutable()` and `mutable()` are
//! defined per read from the view read; the user's jj configuration is not
//! read, so every daemon answers alike.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

use futures::StreamExt as _;
use jj_lib::backend::{BackendError, CommitId};
use jj_lib::fileset::FilesetAliasesMap;
use jj_lib::object_id::{HexPrefix, ObjectId as _, PrefixResolution};
use jj_lib::op_store::RefTarget;
use jj_lib::ref_name::{RefName, RemoteName, WorkspaceName};
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use jj_lib::revset::{
    self as jj_revset, PartialSymbolResolver, Revset, RevsetAliasesMap, RevsetDiagnostics,
    RevsetEvaluationError, RevsetExtensions, RevsetParseContext, RevsetParseError,
    RevsetResolutionError, RevsetWorkspaceContext, SymbolResolver, SymbolResolverExtension,
    UserRevsetExpression,
};
use jj_lib::ui_path::RepoPathUiConverter;

use reef_error::id_prefix::{self, IdPrefix};

use super::git_check::{self, Lookup};
use super::git_tree::CheckLimit;
use super::oplog;
use super::repo::{ChangeIdHex, CommitIdHex};
use super::workspace::Resolved;
use crate::error::{Classify, ErrorKind, classify_by_source};

/// Reef's default log set: every working copy, every visible mutable commit
/// (each mutable head and its ancestors back to `trunk()`), and `trunk()`.
pub const DEFAULT_LOG: &str = "trunk() | working_copies() | mutable()";

/// The remote whose default branch and remote-tracking bookmarks
/// [`trunk`] tries.
pub const DEFAULT_REMOTE: &str = "origin";

/// The remote whose bookmarks are git's own refs.
pub(crate) const GIT_REMOTE: &str = "git";

tokio::task_local! {
    /// Set by [`resolve_revision`] when it resolves a git id, for a caller that tells whoever
    /// asked (the daemon's `reef-resolved-from`). The caller scopes it.
    pub static RESOLVED_FROM_GIT: Arc<AtomicBool>;
}

/// How many commit ids [`RevisionError::Ambiguous`] lists at most.
pub const MAX_LISTED: usize = 10;

/// The workspace names a revset is parsed with to learn whether it uses
/// `@`: a revset that names neither explicitly parses the same with both
/// unless it says `@`.
const PROBE_A: &str = "\u{0}reef-probe-a";
const PROBE_B: &str = "\u{0}reef-probe-b";

/// The repository's trunk: the first default-start bookmark (R1.31) that
/// exists in a view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trunk {
    /// The commit it points at.
    pub commit_id: CommitIdHex,
    /// The bookmark: `main`, or `main@origin` for a remote-tracking one.
    pub bookmark: String,
}

/// The bookmarks [`trunk`] tries, in order, as (name, remote): `main`; the
/// branch `origin/HEAD` names, local then remote-tracking, so a stale
/// local `master` beside a remote whose default is now `main` does not
/// win; `master` and `trunk`; then `main`, `master` and `trunk` on
/// `origin`.
pub fn default_candidates(origin_head: Option<&str>) -> Vec<(String, Option<&'static str>)> {
    let mut candidates: Vec<(String, Option<&'static str>)> = Vec::new();
    let mut push = |name: &str, remote| {
        // origin's HEAD is often `main` or `master`: each is tried once.
        if !candidates.iter().any(|(n, r)| n == name && *r == remote) {
            candidates.push((name.to_owned(), remote));
        }
    };
    push("main", None);
    if let Some(head) = origin_head {
        push(head, None);
        push(head, Some(DEFAULT_REMOTE));
    }
    for name in ["master", "trunk"] {
        push(name, None);
    }
    for name in ["main", "master", "trunk"] {
        push(name, Some(DEFAULT_REMOTE));
    }
    candidates
}

/// Each of [`default_candidates`] that exists in `repo`'s view, in order,
/// with its target. origin's HEAD is read from git's refs as they are
/// now, whatever operation `repo` is loaded at.
fn present_candidates(
    repo: &ReadonlyRepo,
) -> impl Iterator<Item = (String, Option<&'static str>, &RefTarget)> {
    let origin_head = super::git::remote_head(repo.store(), DEFAULT_REMOTE);
    let view = repo.view();
    default_candidates(origin_head.as_deref())
        .into_iter()
        .filter_map(move |(name, remote)| {
            let target = match remote {
                None => view.get_local_bookmark(RefName::new(&name)),
                Some(remote) => {
                    &view
                        .get_remote_bookmark(
                            RefName::new(&name).to_remote_symbol(RemoteName::new(remote)),
                        )
                        .target
                }
            };
            (!target.is_absent()).then_some((name, remote, target))
        })
}

/// The names of the bookmarks [`trunk`] reads, in order: each candidate
/// that exists, a conflicted one included, up to the first that is not
/// conflicted, the one it picks.
pub fn trunk_names(repo: &ReadonlyRepo) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for (name, _, target) in present_candidates(repo) {
        let picked = target.as_normal().is_some();
        if !names.contains(&name) {
            names.push(name);
        }
        if picked {
            break;
        }
    }
    names
}

/// The first of [`default_candidates`] that exists in `repo`'s view, a
/// conflicted one skipped with a warning; `None` when there is none.
/// origin's HEAD is read from git's refs as they are now, whatever
/// operation `repo` is loaded at.
pub fn trunk(repo: &ReadonlyRepo) -> Option<Trunk> {
    for (name, remote, target) in present_candidates(repo) {
        let bookmark = match remote {
            None => name,
            Some(remote) => format!("{name}@{remote}"),
        };
        if let Some(id) = target.as_normal() {
            return Some(Trunk {
                commit_id: CommitIdHex::of(id),
                bookmark,
            });
        }
        tracing::warn!("bookmark {bookmark} is conflicted; not using it as trunk()");
    }
    None
}

/// `trunk()`'s remote-tracking bookmark on `origin`, when `trunk()` is a
/// local bookmark and that is a strict descendant of it: where a git user's
/// trunk really is, since their local `main` is rarely fast-forwarded (and
/// a fetch never moves git's checked-out branch). `None` otherwise.
pub async fn trunk_ahead(repo: &ReadonlyRepo) -> Result<Option<Trunk>, jj_lib::index::IndexError> {
    let Some(trunk) = trunk(repo) else {
        return Ok(None);
    };
    if trunk.bookmark.contains('@') {
        return Ok(None);
    }
    let symbol = RefName::new(&trunk.bookmark).to_remote_symbol(RemoteName::new(DEFAULT_REMOTE));
    let Some(ahead) = repo.view().get_remote_bookmark(symbol).target.as_normal() else {
        return Ok(None);
    };
    let local = trunk.commit_id.to_id();
    if *ahead == local || !repo.index().is_ancestor(&local, ahead).await? {
        return Ok(None);
    }
    Ok(Some(Trunk {
        commit_id: CommitIdHex::of(ahead),
        bookmark: format!("{}@{DEFAULT_REMOTE}", trunk.bookmark),
    }))
}

/// Where trunk has landed: [`trunk_ahead`] when the local bookmark lags
/// `origin`'s, else [`trunk`]. Reef's `immutable_heads()` is `trunk() |
/// tags()`, so commits between the two are landed yet `mutable()`.
pub async fn landed_trunk(repo: &ReadonlyRepo) -> Result<Option<Trunk>, jj_lib::index::IndexError> {
    Ok(match trunk_ahead(repo).await? {
        Some(ahead) => Some(ahead),
        None => trunk(repo),
    })
}

/// Whether `commit` is an ancestor of `trunk`, the index lookup
/// `ExplainLines` and `ExplainChanges` make (R3.37).
pub async fn is_ancestor(
    repo: &ReadonlyRepo,
    commit: &CommitIdHex,
    trunk: &CommitIdHex,
) -> Result<bool, jj_lib::index::IndexError> {
    repo.index()
        .is_ancestor(&commit.to_id(), &trunk.to_id())
        .await
}

/// Whether `repo`'s index holds `commit`, which [`is_ancestor`] requires of
/// both its arguments.
///
/// # Errors
///
/// The index cannot be read.
pub async fn has_commit(
    repo: &ReadonlyRepo,
    commit: &CommitIdHex,
) -> Result<bool, jj_lib::index::IndexError> {
    repo.index().has_id(&commit.to_id()).await
}

/// The bookmarks the daemon's landings landed on, or are queued to land
/// on (#479): their history is landed, as `trunk()`'s is. Plain data from
/// the daemon's records, since reef-lib reads no database (ADR 0007).
/// Sorted, without duplicates. There is no `Default`: no destination is
/// written [`Destinations::none`], so a reader sees the choice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Destinations(Vec<String>);

impl Destinations {
    /// The set of `names`.
    pub fn new(names: impl IntoIterator<Item = String>) -> Destinations {
        let names: std::collections::BTreeSet<String> = names.into_iter().collect();
        Destinations(names.into_iter().collect())
    }

    /// No destination beside `trunk()`: a repository with no daemon's
    /// records, as in tests and benchmarks.
    pub fn none() -> Destinations {
        Destinations(Vec::new())
    }

    /// The names, sorted.
    pub fn names(&self) -> &[String] {
        &self.0
    }
}

/// Each side of each bookmark of `names` in `repo`'s view, local and on
/// every remote but git's, with its label (`release`, `release@origin`),
/// one per commit, in the order of `names`. Undo protects what every remote
/// holds (S-348); [`destination_head`] counts only `origin` (#564).
pub(crate) fn destination_heads(repo: &ReadonlyRepo, names: &[String]) -> Vec<(String, CommitId)> {
    destination_heads_on(repo, names, |remote| remote.as_str() != GIT_REMOTE)
}

/// Each side of each bookmark of `names` in `repo`'s view, local and on
/// the remotes `wanted` accepts, with its label (`release`,
/// `release@origin`), one per commit, in the order of `names`.
fn destination_heads_on(
    repo: &ReadonlyRepo,
    names: &[String],
    wanted: impl Fn(&RemoteName) -> bool,
) -> Vec<(String, CommitId)> {
    let view = repo.view();
    let mut heads: Vec<(String, CommitId)> = Vec::new();
    for name in names {
        let name_ref = RefName::new(name);
        for id in view.get_local_bookmark(name_ref).adds().flatten() {
            heads.push((name.clone(), id.clone()));
        }
        for (remote, _) in view.remote_views() {
            if !wanted(remote) {
                continue;
            }
            let target = &view
                .get_remote_bookmark(name_ref.to_remote_symbol(remote))
                .target;
            for id in target.adds().flatten() {
                heads.push((format!("{name}@{}", remote.as_str()), id.clone()));
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    heads.retain(|(_, id)| seen.insert(id.clone()));
    heads
}

/// The label of the first of `heads` that `commit` is, or is an ancestor
/// of. One lazy walk from the heads answers whether any holds it, and
/// stops at the commit's position, so a new commit costs little however
/// many heads there are (issue #248's snapshot check); naming the head
/// walks only then.
async fn holding(
    repo: &ReadonlyRepo,
    commit: &CommitId,
    heads: Vec<(String, CommitId)>,
) -> Result<Option<String>, RevisionError> {
    if heads.is_empty() {
        return Ok(None);
    }
    let ids: Vec<CommitId> = heads.iter().map(|(_, id)| id.clone()).collect();
    let under = jj_lib::revset::ResolvedRevsetExpression::commits(vec![commit.clone()])
        .intersection(&jj_lib::revset::ResolvedRevsetExpression::commits(ids).ancestors())
        .evaluate(repo)
        .map_err(RevisionError::Evaluation)?;
    if under.is_empty().await.map_err(RevisionError::Evaluation)? {
        return Ok(None);
    }
    for (label, head) in heads {
        if repo
            .index()
            .is_ancestor(commit, &head)
            .await
            .map_err(|error| RevisionError::Other(error.into()))?
        {
            return Ok(Some(label));
        }
    }
    Ok(None)
}

/// The side of a landing destination `commit` is, or is an ancestor of, in
/// `repo`'s view (#479): `release`, or `release@origin` for `origin`'s.
/// Another remote's bookmark of the same name, such as a fork's, is not a
/// side (#564). A local bookmark `trunk()` picks is left to
/// [`immutable_head`]'s own rule; a conflicted candidate it skips is not,
/// nor a local bookmark whose remote side it fell back to.
pub async fn destination_head(
    repo: &ReadonlyRepo,
    destinations: &Destinations,
    commit: &CommitIdHex,
) -> Result<Option<String>, RevisionError> {
    if destinations.names().is_empty() {
        return Ok(None);
    }
    let trunk = present_candidates(repo)
        .find(|(_, _, target)| target.as_normal().is_some())
        .and_then(|(name, remote, _)| remote.is_none().then_some(name));
    let names: Vec<String> = destinations
        .names()
        .iter()
        .filter(|name| trunk.as_ref() != Some(*name))
        .cloned()
        .collect();
    let heads = destination_heads_on(repo, &names, |remote| remote.as_str() == DEFAULT_REMOTE);
    holding(repo, &commit.to_id(), heads).await
}

/// What makes a commit immutable: the head of `immutable()` it is under.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImmutableHead {
    /// It is in `::trunk()`; the bookmark, as [`Trunk::bookmark`].
    Trunk(String),
    /// It has landed on another destination ([`destination_head`]): the
    /// bookmark's side, `release` or `release@origin`.
    Destination(String),
    /// It is an ancestor of this tag (or the tag's commit).
    Tag(String),
}

impl ImmutableHead {
    /// The head's name: the bookmark, or the tag.
    pub fn name(&self) -> &str {
        match self {
            ImmutableHead::Trunk(name)
            | ImmutableHead::Destination(name)
            | ImmutableHead::Tag(name) => name,
        }
    }
}

impl std::fmt::Display for ImmutableHead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ImmutableHead::Trunk(bookmark) | ImmutableHead::Destination(bookmark) => {
                f.write_str(bookmark)
            }
            ImmutableHead::Tag(tag) => write!(f, "tag {tag}"),
        }
    }
}

/// Whether `commit` is in Reef's `immutable()` (`::(trunk() | tags())`,
/// the root aside), under [`trunk_ahead`], or under one of `destinations`
/// ([`destination_head`]), in `repo`'s view, and under which head:
/// `trunk()` first, then its remote bookmark when ahead, then the
/// destinations, then the tags in name order. One index ancestry test for
/// `trunk()`; the destinations and the tags are each tested with one lazy
/// walk from their heads, which stops at the commit's position.
pub async fn immutable_head(
    repo: &ReadonlyRepo,
    destinations: &Destinations,
    commit: &CommitIdHex,
) -> Result<Option<ImmutableHead>, RevisionError> {
    let id = &commit.to_id();
    let index_error = |error: jj_lib::index::IndexError| RevisionError::Other(error.into());
    if let Some(trunk) = trunk(repo)
        && repo
            .index()
            .is_ancestor(id, &trunk.commit_id.to_id())
            .await
            .map_err(index_error)?
    {
        return Ok(Some(ImmutableHead::Trunk(trunk.bookmark)));
    }
    // A git user's local `main` is rarely fast-forwarded: what the remote's
    // `main` has is landed too (#259).
    if let Some(ahead) = trunk_ahead(repo).await.map_err(index_error)?
        && repo
            .index()
            .is_ancestor(id, &ahead.commit_id.to_id())
            .await
            .map_err(index_error)?
    {
        return Ok(Some(ImmutableHead::Trunk(ahead.bookmark)));
    }
    if let Some(head) = destination_head(repo, destinations, commit).await? {
        return Ok(Some(ImmutableHead::Destination(head)));
    }
    let tags: Vec<(String, CommitId)> = repo
        .view()
        .local_tags()
        .filter_map(|(name, target)| Some((name.as_str().to_owned(), target.as_normal()?.clone())))
        .collect();
    Ok(holding(repo, id, tags).await?.map(ImmutableHead::Tag))
}

/// What a revset is parsed against besides the view.
#[derive(Clone, Copy, Debug)]
pub struct RevsetScope<'a> {
    /// The jj workspace `@` names (`reef-<id>`); `None` when the request
    /// names no workspace, which makes `@` [`RevisionError::WorkspaceRequired`].
    pub workspace: Option<&'a str>,
    /// The email `mine()` matches.
    pub user_email: &'a str,
    /// The registered root: `files()` patterns are relative to it.
    pub root: &'a Path,
}

/// A parsed revision or revset.
#[derive(Clone, Debug)]
pub struct ParsedRevset {
    text: String,
    expression: Arc<UserRevsetExpression>,
    uses_working_copy: bool,
}

impl ParsedRevset {
    /// The text as given.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Whether the expression names the request workspace's working-copy
    /// commit, `@`: a read of it snapshots first.
    pub fn uses_working_copy(&self) -> bool {
        self.uses_working_copy
    }
}

/// Failure to parse, resolve, or evaluate a revision or revset.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RevisionError {
    /// A required revision is empty.
    #[error("a revision is required")]
    Required,
    /// The text uses `@` and the request names no workspace.
    #[error("{revision:?} uses `@`, which needs a workspace")]
    WorkspaceRequired {
        /// The text.
        revision: String,
    },
    /// The text does not parse. The message is jj's, with its position.
    #[error("{revision:?} is not a valid revset: {message}")]
    Parse {
        /// The text.
        revision: String,
        /// jj's message.
        message: String,
    },
    /// A symbol names nothing.
    #[error(
        "{revision:?}: revision {name:?} does not exist{}",
        old.as_ref().map(ToString::to_string).unwrap_or_default()
    )]
    NotFound {
        /// The text.
        revision: String,
        /// The symbol.
        name: String,
        /// Similar names jj suggests.
        candidates: Vec<String>,
        /// What `name` may be of an id from before the repository moved to Reef.
        old: Option<OldId>,
    },
    /// Checking whether a git id is a commit here stopped at what one call may hash. What was
    /// checked is kept, so the same call again goes on.
    #[error(
        "{revision:?}: checking whether this is a commit from before the repository moved to Reef stopped at the limit of one call"
    )]
    CheckLimit {
        /// The text.
        revision: String,
    },
    /// The revision names no commit (an empty revset).
    #[error("{revision:?} names no commit")]
    Empty {
        /// The text.
        revision: String,
    },
    /// An id prefix shared by several commits or changes.
    #[error("{revision:?}: id prefix {prefix:?} is ambiguous")]
    AmbiguousPrefix {
        /// The text.
        revision: String,
        /// The prefix.
        prefix: String,
    },
    /// Several commits where one is required: a divergent change, a
    /// conflicted bookmark, or a revset of several.
    #[error("{revision:?} names {} commits where one is required", if *.more { format!("more than {}", commit_ids.len()) } else { commit_ids.len().to_string() })]
    Ambiguous {
        /// The text.
        revision: String,
        /// The commits, at most [`MAX_LISTED`].
        commit_ids: Vec<CommitIdHex>,
        /// More commits than `commit_ids` lists.
        more: bool,
    },
    /// The workspace `@` (or `<name>@`) names has no working-copy commit in
    /// the view read.
    #[error("workspace {workspace} has no working-copy commit at operation {at_operation}")]
    WorkingCopyNotFound {
        /// The jj workspace name.
        workspace: String,
        /// The operation read.
        at_operation: String,
    },
    /// A commit could not be read.
    #[error("failed to read a commit")]
    Backend(#[from] BackendError),
    /// Evaluating the revset failed.
    #[error("failed to evaluate the revset")]
    Evaluation(#[source] RevsetEvaluationError),
    /// Resolving a symbol failed for another reason (the index).
    #[error("failed to resolve the revset")]
    Other(#[source] Box<dyn std::error::Error + Send + Sync>),
}

impl Classify for RevisionError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::Required
            | Self::WorkspaceRequired { .. }
            | Self::Parse { .. }
            | Self::AmbiguousPrefix { .. }
            | Self::Ambiguous { .. } => ErrorKind::InvalidArgument,
            Self::NotFound { .. } | Self::Empty { .. } | Self::WorkingCopyNotFound { .. } => {
                ErrorKind::NotFound
            }
            Self::CheckLimit { .. } => ErrorKind::Unavailable,
            Self::Backend(error) => classify_by_source(error),
            Self::Evaluation(error) => classify_by_source(error),
            Self::Other(error) => classify_by_source(&**error),
        }
    }
}

/// Why a name that does not exist looks like a git commit id from before the repository moved
/// to Reef (ADR 0128 decision 15).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OldId {
    /// It may be part of one. Only all of an old id resolves.
    Partial,
    /// It is one, named inside a larger revset; the commit it is now.
    Moved(CommitIdHex),
}

impl std::fmt::Display for OldId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Partial => f.write_str(
                "; it may be an id from before the repository moved to Reef, which resolves only in full",
            ),
            Self::Moved(now) => write!(
                f,
                "; it is a git commit id from before the repository moved to Reef, and that commit is now {}",
                now.as_str()
            ),
        }
    }
}

/// Resolves change id prefixes written in hex, as Reef's responses spell
/// them, after jj's own resolvers. `<hex>/<n>` names the n-th commit of a
/// divergent change, as jj's reverse-hex form does.
#[derive(Debug)]
pub struct HexChangeIds;

impl SymbolResolverExtension for HexChangeIds {
    fn new_resolvers<'a>(
        &self,
        _context_repo: &'a dyn jj_lib::repo::Repo,
    ) -> Vec<Box<dyn PartialSymbolResolver + 'a>> {
        vec![Box::new(HexChangeResolver)]
    }
}

struct HexChangeResolver;

impl PartialSymbolResolver for HexChangeResolver {
    fn resolve_symbol(
        &self,
        repo: &dyn jj_lib::repo::Repo,
        symbol: &str,
    ) -> Result<Option<CommitId>, RevsetResolutionError> {
        let Some(change) = id_prefix::id_prefixes(symbol)
            .into_iter()
            .find_map(|form| match form {
                IdPrefix::Change(change) => Some(change),
                IdPrefix::Commit(_) => None,
            })
        else {
            return Ok(None);
        };
        let Some(prefix) = HexPrefix::try_from_hex(&change.hex) else {
            return Ok(None);
        };
        // jj's own resolvers block on the index the same way; this never
        // runs on an async executor's worker (R2.02).
        let targets = match pollster::block_on(repo.resolve_change_id_prefix(&prefix))
            .map_err(|error| RevsetResolutionError::Other(error.into()))?
        {
            PrefixResolution::NoMatch => return Ok(None),
            PrefixResolution::AmbiguousMatch => {
                return Err(RevsetResolutionError::AmbiguousChangeIdPrefix(change.hex));
            }
            PrefixResolution::SingleMatch(targets) => targets,
        };
        if let Some(offset) = change.offset {
            return Ok(targets.at_offset(offset).cloned());
        }
        let visible: Vec<(usize, CommitId)> = targets
            .visible_with_offsets()
            .map(|(i, id)| (i, id.clone()))
            .collect();
        match visible.as_slice() {
            [] => Ok(None),
            [(_, id)] => Ok(Some(id.clone())),
            _ => Err(RevsetResolutionError::DivergentChangeId {
                symbol: change.hex,
                visible_targets: visible,
            }),
        }
    }
}

static EXTENSIONS: LazyLock<RevsetExtensions> = LazyLock::new(|| {
    let mut extensions = RevsetExtensions::new();
    extensions.add_symbol_resolver(Box::new(HexChangeIds));
    extensions
});

/// Reef's aliases over `repo`'s view.
fn aliases(repo: &ReadonlyRepo) -> RevsetAliasesMap {
    let trunk = trunk(repo).map_or_else(
        || "root()".to_owned(),
        |trunk| format!("commit_id(\"{}\")", trunk.commit_id),
    );
    let mut map = RevsetAliasesMap::new();
    for (decl, defn) in [
        ("trunk()", trunk.as_str()),
        ("immutable_heads()", "trunk() | tags()"),
        ("immutable()", "::(immutable_heads() | root())"),
        ("mutable()", "~immutable()"),
    ] {
        if let Err(error) = map.insert(decl, defn, None) {
            tracing::error!(error = %error, "Reef's alias {decl} does not parse");
        }
    }
    map
}

fn parse_as(
    text: &str,
    aliases: &RevsetAliasesMap,
    scope: &RevsetScope<'_>,
    now: &jiff::Zoned,
    workspace: &str,
) -> Result<Arc<UserRevsetExpression>, RevsetParseError> {
    let converter = RepoPathUiConverter::Fs {
        cwd: scope.root.to_owned(),
        base: scope.root.to_owned(),
    };
    let fileset_aliases = FilesetAliasesMap::new();
    let context = RevsetParseContext {
        aliases_map: aliases,
        local_variables: HashMap::new(),
        user_email: scope.user_email,
        current_time: now.clone(),
        default_ignored_remote: Some(RemoteName::new("git")),
        fileset_aliases_map: &fileset_aliases,
        extensions: &EXTENSIONS,
        workspace: Some(RevsetWorkspaceContext {
            path_converter: &converter,
            workspace_name: WorkspaceName::new(workspace),
        }),
    };
    let mut diagnostics = RevsetDiagnostics::new();
    let expression = jj_revset::parse(&mut diagnostics, text, &context)?;
    for warning in &diagnostics {
        tracing::debug!(error = %warning, "revset parse warning in {text:?}");
    }
    Ok(expression)
}

/// Parses `text` against `repo`'s view. `files()` works without a request
/// workspace; `@` does not.
///
/// Whether the expression uses `@` is learned by parsing it as two
/// workspaces no one can name: only `@` itself differs between the two
/// parses (jj-lib keeps its expression walkers private, so the parsed
/// expressions are compared by their `Debug` forms).
pub fn parse(
    repo: &ReadonlyRepo,
    text: &str,
    scope: &RevsetScope<'_>,
) -> Result<ParsedRevset, RevisionError> {
    let aliases = aliases(repo);
    // One instant for every parse: a relative date (`after:"1 hour ago"`)
    // must resolve alike in the probes, or they would differ without `@`.
    let now = jiff::Zoned::now();
    let invalid = |error: RevsetParseError| RevisionError::Parse {
        revision: text.to_owned(),
        message: error.to_string(),
    };
    let probe = parse_as(text, &aliases, scope, &now, PROBE_A).map_err(invalid)?;
    let other = parse_as(text, &aliases, scope, &now, PROBE_B).map_err(invalid)?;
    let uses_working_copy = format!("{probe:?}") != format!("{other:?}");
    let expression = if uses_working_copy {
        let Some(workspace) = scope.workspace else {
            return Err(RevisionError::WorkspaceRequired {
                revision: text.to_owned(),
            });
        };
        parse_as(text, &aliases, scope, &now, workspace).map_err(invalid)?
    } else {
        other
    };
    Ok(ParsedRevset {
        text: text.to_owned(),
        expression,
        uses_working_copy,
    })
}

fn resolution(revision: &str, error: RevsetResolutionError) -> RevisionError {
    let revision = revision.to_owned();
    match error {
        RevsetResolutionError::NoSuchRevision { name, candidates } => RevisionError::NotFound {
            revision,
            name,
            candidates,
            old: None,
        },
        RevsetResolutionError::WorkspaceMissingWorkingCopy { name } => {
            RevisionError::WorkingCopyNotFound {
                workspace: name.as_str().to_owned(),
                at_operation: String::new(),
            }
        }
        RevsetResolutionError::EmptyString => RevisionError::Parse {
            revision,
            message: "an empty string is not a valid revision".to_owned(),
        },
        RevsetResolutionError::AmbiguousCommitIdPrefix(prefix)
        | RevsetResolutionError::AmbiguousChangeIdPrefix(prefix) => {
            RevisionError::AmbiguousPrefix { revision, prefix }
        }
        RevsetResolutionError::DivergentChangeId {
            visible_targets, ..
        } => {
            let more = visible_targets.len() > MAX_LISTED;
            RevisionError::Ambiguous {
                revision,
                commit_ids: visible_targets
                    .iter()
                    .take(MAX_LISTED)
                    .map(|(_, id)| CommitIdHex::of(id))
                    .collect(),
                more,
            }
        }
        RevsetResolutionError::ConflictedRef { targets, .. } => RevisionError::Ambiguous {
            revision,
            more: targets.len() > MAX_LISTED,
            commit_ids: targets
                .iter()
                .take(MAX_LISTED)
                .map(CommitIdHex::of)
                .collect(),
        },
        RevsetResolutionError::Backend(error) => RevisionError::Backend(error),
        RevsetResolutionError::Other(error) => RevisionError::Other(error),
    }
}

/// Resolves and evaluates `parsed` against `repo`'s view. A repository
/// that borrows a later head's index (R2.12, [`oplog::is_shared`]) would
/// count that index's later commits in a few lookups ([`counts_the_index`]);
/// those are resolved against jj's own index for its operation instead.
/// When jj cannot build that index (a GC-kept copy of an operation from
/// before GC), the shared answer stands.
pub(crate) fn evaluate<'a>(
    repo: &'a ReadonlyRepo,
    parsed: &ParsedRevset,
) -> Result<Box<dyn Revset + 'a>, RevisionError> {
    if oplog::is_shared(repo)
        && counts_the_index(parsed)
        && let Ok(exact) = pollster::block_on(repo.loader().load_at(repo.operation()))
    {
        return evaluate_in(&exact, parsed);
    }
    evaluate_in(repo, parsed)
}

/// Whether resolving `parsed` looks past the visible commits into every
/// commit the index holds: a change offset (`<id>/<n>`, so any `/`),
/// `change_id()` or `commit_id()`, or a symbol the user typed that could be
/// an id prefix shorter than a change id (hex, or jj's reverse hex). A
/// prefix's uniqueness, and whether it names a commit or a change, depends
/// on every commit indexed.
fn counts_the_index(parsed: &ParsedRevset) -> bool {
    if parsed.text.contains('/') {
        return true;
    }
    let expression = format!("{:?}", parsed.expression);
    if expression.contains("ChangeId(") || expression.contains("CommitId(") {
        return true;
    }
    let id_like = |token: &str| (1..32).contains(&token.len()) && id_prefix::is_id_prefix(token);
    parsed
        .text
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|token| id_like(token))
        .any(|token| expression.contains(&format!("Symbol({token:?})")))
}

fn evaluate_in(
    repo: &ReadonlyRepo,
    parsed: &ParsedRevset,
) -> Result<Box<dyn Revset>, RevisionError> {
    let symbols = SymbolResolver::new(repo, EXTENSIONS.symbol_resolvers());
    let resolved = parsed
        .expression
        .resolve_user_expression(repo, &symbols)
        .map_err(|error| explained(repo, resolution(&parsed.text, error)))?;
    resolved.evaluate().map_err(RevisionError::Evaluation)
}

/// `error` with what only the repository it was read from can add.
fn explained(repo: &ReadonlyRepo, error: RevisionError) -> RevisionError {
    match error {
        RevisionError::WorkingCopyNotFound { workspace, .. } => {
            RevisionError::WorkingCopyNotFound {
                workspace,
                at_operation: repo.op_id().hex(),
            }
        }
        RevisionError::NotFound {
            revision,
            name,
            candidates,
            ..
        } => match old_id(repo, &name) {
            Ok(old) => RevisionError::NotFound {
                revision,
                name,
                candidates,
                old,
            },
            Err(error) => RevisionError::Backend(error),
        },
        error => error,
    }
}

/// What `name`, which names nothing, may be of an old id. Only a checked pair says which
/// commit a whole one is now.
fn old_id(repo: &ReadonlyRepo, name: &str) -> Result<Option<OldId>, BackendError> {
    let name = name.to_ascii_lowercase();
    if git_check::git_id_bytes(&name).is_none() {
        let partial = is_partial_id(&name) && git_check::holds_git_commits(repo)?;
        return Ok(partial.then_some(OldId::Partial));
    }
    let Some(now) = git_check::checked_commit(repo, &name)?.and_then(CommitId::try_from_hex) else {
        return Ok(None);
    };
    let here = pollster::block_on(repo.index().has_id(&now))
        .map_err(|error| BackendError::Other(Box::new(error)))?;
    Ok(here.then(|| OldId::Moved(CommitIdHex::of(&now))))
}

/// The one commit `parsed` names: none is [`RevisionError::Empty`], several
/// are [`RevisionError::Ambiguous`]. A commit named by id that is hidden at
/// the operation read resolves, as in jj.
pub async fn resolve_one(
    repo: &ReadonlyRepo,
    parsed: &ParsedRevset,
) -> Result<Resolved, RevisionError> {
    let revset = evaluate(repo, parsed)?;
    let ids: Vec<CommitId> = revset
        .stream()
        .take(MAX_LISTED + 1)
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect::<Result<_, _>>()
        .map_err(RevisionError::Evaluation)?;
    match ids.as_slice() {
        [] => Err(RevisionError::Empty {
            revision: parsed.text.clone(),
        }),
        [id] => {
            let commit = repo.store().get_commit_async(id).await?;
            Ok(Resolved {
                commit_id: CommitIdHex::of(id),
                change_id: ChangeIdHex::of(commit.change_id()),
            })
        }
        several => Err(RevisionError::Ambiguous {
            revision: parsed.text.clone(),
            more: several.len() > MAX_LISTED,
            commit_ids: several
                .iter()
                .take(MAX_LISTED)
                .map(CommitIdHex::of)
                .collect(),
        }),
    }
}

/// How many commits `parsed` names. Walks the whole set.
pub fn count(repo: &ReadonlyRepo, parsed: &ParsedRevset) -> Result<usize, RevisionError> {
    let revset = evaluate(repo, parsed)?;
    let mut stream = revset.stream();
    let mut count = 0;
    while let Some(id) = pollster::block_on(stream.next()) {
        id.map_err(RevisionError::Evaluation)?;
        count += 1;
    }
    Ok(count)
}

/// [`parse`] then [`resolve_one`], with an empty `text`
/// [`RevisionError::Required`]. A `text` that is a full git id, in either case, and names
/// nothing else resolves to the commit checked to be that git commit, and sets
/// [`RESOLVED_FROM_GIT`].
pub async fn resolve_revision(
    repo: &ReadonlyRepo,
    text: &str,
    scope: &RevsetScope<'_>,
) -> Result<Resolved, RevisionError> {
    resolve_revision_within(repo, text, scope, CheckLimit::default()).await
}

/// [`resolve_revision`], hashing no more than `limit` to check a git id.
pub async fn resolve_revision_within(
    repo: &ReadonlyRepo,
    text: &str,
    scope: &RevsetScope<'_>,
    limit: CheckLimit,
) -> Result<Resolved, RevisionError> {
    if text.trim().is_empty() {
        return Err(RevisionError::Required);
    }
    let parsed = parse(repo, text, scope)?;
    match resolve_one(repo, &parsed).await {
        Err(RevisionError::NotFound {
            revision,
            name,
            candidates,
            old,
        }) if name == text.trim() => {
            if let Some(git_id) = git_check::git_id_bytes(&name.to_ascii_lowercase())
                && let Some(found) = resolve_git_id(repo, &git_id, &revision, limit).await?
            {
                return Ok(found);
            }
            Err(RevisionError::NotFound {
                revision,
                name,
                candidates,
                old,
            })
        }
        other => other,
    }
}

/// `text` under the id its commit has now, when it is a full git commit id this repository no
/// longer calls any commit by: for a write that takes commit ids and no other revision.
pub(crate) async fn renamed_commit(
    repo: &ReadonlyRepo,
    text: &str,
) -> Result<Option<CommitIdHex>, RevisionError> {
    let Some(git_id) = git_check::git_id_bytes(text) else {
        return Ok(None);
    };
    if git_id.len() == repo.store().commit_id_length()
        && repo
            .index()
            .has_id(&CommitId::from_bytes(&git_id))
            .await
            .map_err(|error| RevisionError::Other(Box::new(error)))?
    {
        return Ok(None);
    }
    let found = resolve_git_id(repo, &git_id, text, CheckLimit::default()).await?;
    Ok(found.map(|found| found.commit_id))
}

/// Lowercase hex that could be the start of a git id. A change id written in hex is 32 digits,
/// and is not one.
fn is_partial_id(text: &str) -> bool {
    (4..64).contains(&text.len())
        && text.len() != 32
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

async fn resolve_git_id(
    repo: &ReadonlyRepo,
    git_id: &[u8],
    revision: &str,
    limit: CheckLimit,
) -> Result<Option<Resolved>, RevisionError> {
    let id = match git_check::commit_for_git_id(repo, git_id, limit).await? {
        Lookup::Found(id) => id,
        Lookup::Missing => return Ok(None),
        Lookup::OverLimit => {
            return Err(RevisionError::CheckLimit {
                revision: revision.to_owned(),
            });
        }
    };
    let commit = repo.store().get_commit_async(&id).await?;
    let _ = RESOLVED_FROM_GIT.try_with(|resolved| resolved.store(true, Ordering::Relaxed));
    Ok(Some(Resolved {
        commit_id: CommitIdHex::of(&id),
        change_id: ChangeIdHex::of(commit.change_id()),
    }))
}

impl super::repo::Repo {
    /// Resolves `text`, a revset naming one commit, in this repository's
    /// loaded view, with `@` this workspace's working-copy commit (R2.02).
    #[tracing::instrument(skip_all, fields(repo = %self.workspace_root().display()))]
    pub async fn resolve_revision(&self, text: &str) -> Result<Resolved, RevisionError> {
        let scope = RevsetScope {
            workspace: Some(self.workspace_name()),
            user_email: self.workspace.settings().user_email(),
            root: self.workspace_root(),
        };
        resolve_revision(&self.repo, text, &scope)
            .await
            .inspect_err(|error| crate::log_failure!(error))
    }
}
