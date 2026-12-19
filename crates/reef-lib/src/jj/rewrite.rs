//! The write side over commits (R2.03, ADR 0031): describing and
//! abandoning a commit, with the checks every such write makes first.
//!
//! A write resolves its revision with [`writable`], which refuses what it
//! must not rewrite (an immutable or hidden commit, or one other than the
//! caller expected) and lists the jj workspaces the write moves, then runs
//! [`Repo::describe_commit`] or [`Repo::abandon_commit`] in one operation.

use jj_lib::backend::{BackendError, CommitId};
use jj_lib::commit::Commit;
use jj_lib::index::IndexError;
use jj_lib::object_id::ObjectId;
use jj_lib::ref_name::{WorkspaceName, WorkspaceNameBuf};
use jj_lib::repo::{CheckOutCommitError, ReadonlyRepo, Repo as _};
use jj_lib::revset::RevsetExpression;
use jj_lib::rewrite::{RebaseOptions, RewriteRefsOptions};
use jj_lib::transaction::TransactionCommitError;

use super::log::Describer;
use super::oplog::OpMeta;
use super::repo::{ChangeIdHex, CommitIdHex, OperationIdHex, Repo};
use super::revset::{self, Destinations, RevisionError, RevsetScope};
use crate::error::{Classify, ErrorKind, classify_by_source};

/// A commit a write may rewrite, as [`writable`] found it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Writable {
    /// The commit.
    pub commit_id: CommitIdHex,
    /// Its change.
    pub change_id: ChangeIdHex,
    /// The change has more than one visible commit.
    pub divergent: bool,
    /// The jj workspaces whose working-copy commit is the commit or one of
    /// its descendants: those a describe or an abandon moves, sorted.
    pub workspaces: Vec<String>,
}

/// What [`Repo::describe_commit`] wrote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Described {
    /// The operation.
    pub op_id: OperationIdHex,
    /// The rewritten commit.
    pub commit_id: CommitIdHex,
}

/// What [`Repo::abandon_commit`] wrote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Abandoned {
    /// The operation.
    pub op_id: OperationIdHex,
    /// For one commit of a divergent change, the commit that took over its
    /// descendants, bookmarks and working copies; `None` for a plain
    /// abandon.
    pub successor: Option<CommitIdHex>,
}

/// What [`Repo::start_on_landed`] wrote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartedOnLanded {
    /// The operation; `None` when nothing was written.
    pub op_id: Option<OperationIdHex>,
    /// Each jj workspace given a new change, with the immutable commit it
    /// was on, which is the new change's parent.
    pub started: Vec<(String, CommitIdHex)>,
}

/// Failure of a describe or an abandon.
#[derive(Debug, thiserror::Error)]
pub enum RewriteError {
    /// The revision did not resolve to one commit.
    #[error("resolve the revision")]
    Revision(#[from] RevisionError),
    /// `expected_commit_id` is not a full commit id in lowercase hex.
    #[error("{0:?} is not a full commit id in lowercase hex")]
    InvalidCommitId(String),
    /// The revision names another commit than the caller expected.
    #[error("the revision names commit {actual}, not the expected {expected}")]
    Mismatch {
        /// What the caller expected.
        expected: CommitIdHex,
        /// What the revision names now.
        actual: CommitIdHex,
    },
    /// The commit is in `immutable()`.
    #[error("commit {0} is immutable")]
    Immutable(CommitIdHex),
    /// The commit has landed on a destination other than `trunk()`
    /// ([`revset::destination_head`], #479).
    #[error("commit {commit_id} has landed on {head}")]
    Landed {
        /// The commit.
        commit_id: CommitIdHex,
        /// The destination's side that holds it: `release`, or
        /// `release@origin`.
        head: String,
    },
    /// The commit is not visible at head; rewriting it would bring it back.
    #[error("commit {0} is hidden; rewriting it would make it visible again")]
    Hidden(CommitIdHex),
    /// The commit a write would act on is the working-copy commit of a
    /// Reef workspace that was moved there from its last snapshot by a
    /// move its next snapshot does not follow (#382, #569,
    /// [`super::snapshot::came_from_snapshot`]), so the commit does not
    /// hold the workspace's files.
    #[error("workspace {workspace} was moved from its last snapshot {from} to {to}")]
    WorkingCopyMoved {
        /// The Reef workspace's id.
        workspace: String,
        /// The commit it last snapshotted.
        from: CommitIdHex,
        /// Its working-copy commit now.
        to: CommitIdHex,
    },
    /// A description with a NUL.
    #[error("a description cannot contain a NUL")]
    InvalidDescription,
    /// A sign-off on a change with no description: it would be only the
    /// trailer (#258).
    #[error("describe the change before signing it off")]
    SignoffWithoutDescription,
    /// Reading or writing a commit failed.
    #[error("failed to read or write a commit")]
    Backend(#[from] BackendError),
    /// The index could not answer.
    #[error("failed to query the index")]
    Index(#[from] IndexError),
    /// Committing the operation failed.
    #[error("failed to commit the operation")]
    Commit(#[from] TransactionCommitError),
    /// Giving a working copy a new commit failed.
    #[error("failed to check out a new working-copy commit")]
    CheckOut(#[from] CheckOutCommitError),
}

impl Classify for RewriteError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::Revision(error) => error.kind(),
            Self::InvalidCommitId(_) | Self::InvalidDescription => ErrorKind::InvalidArgument,
            Self::Mismatch { .. }
            | Self::Immutable(_)
            | Self::Landed { .. }
            | Self::Hidden(_)
            | Self::WorkingCopyMoved { .. }
            | Self::SignoffWithoutDescription => ErrorKind::Conflict,
            Self::Backend(error) => classify_by_source(error),
            Self::Index(error) => classify_by_source(error),
            Self::Commit(error) => classify_by_source(error),
            Self::CheckOut(error) => classify_by_source(error),
        }
    }
}

/// `text` as an expected commit id: `None` when empty; otherwise a full
/// commit id of `repo`'s store in lowercase hex, else
/// [`RewriteError::InvalidCommitId`]. Prefixes are refused: they would
/// weaken the check.
pub fn parse_expected(
    repo: &ReadonlyRepo,
    text: &str,
) -> Result<Option<CommitIdHex>, RewriteError> {
    if text.is_empty() {
        return Ok(None);
    }
    let full = repo.store().commit_id_length() * 2;
    match text.parse::<CommitIdHex>() {
        Ok(id) if text.len() == full => Ok(Some(id)),
        _ => Err(RewriteError::InvalidCommitId(text.to_owned())),
    }
}

/// A description as Reef stores it: with a trailing newline when it is
/// not empty and lacks one, as jj's CLI stores descriptions. A NUL is
/// [`RewriteError::InvalidDescription`].
pub fn normalize_description(text: &str) -> Result<String, RewriteError> {
    if text.contains('\0') {
        return Err(RewriteError::InvalidDescription);
    }
    let mut text = text.to_owned();
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    Ok(text)
}

/// `description` with a `Signed-off-by: <name> <<email>>` trailer, as
/// `git commit -s` adds it (#258): appended to the trailer block when the
/// last paragraph is one, else after a blank line; unchanged when that
/// exact trailer is already there. The result is
/// [`normalize_description`]d. An empty description is
/// [`RewriteError::SignoffWithoutDescription`].
pub fn with_signoff(description: &str, name: &str, email: &str) -> Result<String, RewriteError> {
    let trailer = format!("Signed-off-by: {name} <{email}>");
    let text = normalize_description(description)?;
    let trailers = jj_lib::trailer::parse_description_trailers(&text);
    if trailers
        .iter()
        .any(|found| format!("{}: {}", found.key, found.value.trim()) == trailer)
    {
        return Ok(text);
    }
    let body = text.trim_end_matches('\n');
    if body.trim().is_empty() {
        return Err(RewriteError::SignoffWithoutDescription);
    }
    let separator = if trailers.is_empty() { "\n\n" } else { "\n" };
    normalize_description(&format!("{body}{separator}{trailer}"))
}

/// Resolves `revision` in `repo` for a describe or an abandon: exactly one
/// commit (R2.02's resolution), `expected` if given, mutable, not landed on
/// any of `destinations`, and visible.
pub async fn writable(
    repo: &ReadonlyRepo,
    revision: &str,
    expected: Option<&CommitIdHex>,
    scope: &RevsetScope<'_>,
    destinations: &Destinations,
) -> Result<Writable, RewriteError> {
    let resolved = revset::resolve_revision(repo, revision, scope).await?;
    if let Some(expected) = expected
        && *expected != resolved.commit_id
    {
        return Err(RewriteError::Mismatch {
            expected: expected.clone(),
            actual: resolved.commit_id,
        });
    }
    let info = Describer::new(repo, scope)?
        .describe(&resolved.commit_id)
        .await?;
    if info.immutable {
        return Err(RewriteError::Immutable(resolved.commit_id));
    }
    if let Some(head) = revset::destination_head(repo, destinations, &resolved.commit_id).await? {
        return Err(RewriteError::Landed {
            commit_id: resolved.commit_id,
            head,
        });
    }
    if info.hidden {
        return Err(RewriteError::Hidden(resolved.commit_id));
    }
    let workspaces = workspaces_on_descendants(repo, &resolved.commit_id.to_id()).await?;
    Ok(Writable {
        commit_id: resolved.commit_id,
        change_id: resolved.change_id,
        divergent: info.divergent,
        workspaces,
    })
}

/// Resolves `revision` in `repo` as the parent of a new change (R2.04):
/// [`writable`] without the immutability check, since building on trunk
/// is the usual case. A hidden commit is refused: building on it would make
/// it visible again. `workspaces` are those whose working-copy commit is
/// the commit itself, sorted.
pub async fn buildable(
    repo: &ReadonlyRepo,
    revision: &str,
    expected: Option<&CommitIdHex>,
    scope: &RevsetScope<'_>,
) -> Result<Writable, RewriteError> {
    let resolved = revset::resolve_revision(repo, revision, scope).await?;
    if let Some(expected) = expected
        && *expected != resolved.commit_id
    {
        return Err(RewriteError::Mismatch {
            expected: expected.clone(),
            actual: resolved.commit_id,
        });
    }
    let info = Describer::new(repo, scope)?
        .describe(&resolved.commit_id)
        .await?;
    if info.hidden {
        return Err(RewriteError::Hidden(resolved.commit_id));
    }
    let workspaces = workspaces_at(repo, &resolved.commit_id);
    Ok(Writable {
        commit_id: resolved.commit_id,
        change_id: resolved.change_id,
        divergent: info.divergent,
        workspaces,
    })
}

/// The jj workspaces whose working-copy commit is `commit` itself, sorted
/// (the view keeps them sorted).
pub fn workspaces_at(repo: &ReadonlyRepo, commit: &CommitIdHex) -> Vec<String> {
    let id = commit.to_id();
    repo.view()
        .wc_commit_ids()
        .iter()
        .filter(|(_, wc)| **wc == id)
        .map(|(name, _)| name.as_str().to_owned())
        .collect()
}

/// The jj workspaces whose working-copy commit is `commit` or descends
/// from it, sorted (the view keeps them sorted).
async fn workspaces_on_descendants(
    repo: &ReadonlyRepo,
    commit: &CommitId,
) -> Result<Vec<String>, IndexError> {
    let mut names = Vec::new();
    for (name, wc) in repo.view().wc_commit_ids() {
        if repo.index().is_ancestor(commit, wc).await? {
            names.push(name.as_str().to_owned());
        }
    }
    Ok(names)
}

/// `workspaces` (jj names) ordered descendants first: one whose
/// working-copy commit descends from another's comes before it. Snapshotted
/// in this order, each commit is rewritten before a snapshot of one of its
/// ancestors rebases it, which would make its workspace stale with edits,
/// and diverge (ADR 0018). Names not in the view are left out.
pub async fn descendants_first(
    repo: &ReadonlyRepo,
    workspaces: &[String],
) -> Result<Vec<String>, RewriteError> {
    let view = repo.view();
    let commits: Vec<(&String, &CommitId)> = workspaces
        .iter()
        .filter_map(|name| Some((name, view.get_wc_commit_id(WorkspaceName::new(name))?)))
        .collect();
    let mut keyed = Vec::with_capacity(commits.len());
    for (name, commit) in &commits {
        // How many of the others' commits are proper ancestors of this one:
        // a descendant always has more than its ancestor.
        let mut ancestors = 0usize;
        for (_, other) in &commits {
            if other != commit && repo.index().is_ancestor(other, commit).await? {
                ancestors += 1;
            }
        }
        keyed.push((std::cmp::Reverse(ancestors), (*name).clone()));
    }
    keyed.sort();
    Ok(keyed.into_iter().map(|(_, name)| name).collect())
}

/// One working copy in a view, as a write's follow-up needs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkingCopy {
    /// The jj workspace.
    pub workspace: String,
    /// Its working-copy commit.
    pub commit_id: CommitIdHex,
    /// That commit's change.
    pub change_id: ChangeIdHex,
    /// That commit's tree, as comparable text.
    pub tree: String,
    /// The change has more than one visible commit.
    pub divergent: bool,
}

/// A commit's tree as comparable text.
fn tree_text(commit: &Commit) -> String {
    commit
        .tree_ids()
        .iter()
        .map(ObjectId::hex)
        .collect::<Vec<_>>()
        .join(",")
}

/// Every working copy in `repo`'s view, by jj workspace name.
pub async fn working_copies(repo: &ReadonlyRepo) -> Result<Vec<WorkingCopy>, RewriteError> {
    let mut copies = Vec::new();
    for (name, id) in repo.view().wc_commit_ids() {
        copies.push(working_copy(repo, name.as_str(), id).await?);
    }
    Ok(copies)
}

/// The working copy `name` on commit `id` in `repo`.
async fn working_copy(
    repo: &ReadonlyRepo,
    name: &str,
    id: &CommitId,
) -> Result<WorkingCopy, RewriteError> {
    let commit = repo.store().get_commit_async(id).await?;
    let divergent = repo
        .resolve_change_id(commit.change_id())
        .await
        .map_err(|error| RewriteError::Revision(RevisionError::Other(error.into())))?
        .is_some_and(|targets| targets.is_divergent());
    Ok(WorkingCopy {
        workspace: name.to_owned(),
        commit_id: CommitIdHex::of(commit.id()),
        change_id: ChangeIdHex::of(commit.change_id()),
        tree: tree_text(&commit),
        divergent,
    })
}

/// The working copies other than `skip` whose commit an operation moved
/// from `before` to `after` (a snapshot's rebase of descendants, #91 and
/// #202), each as `(before, after)`, descendants first. Reads only the
/// commits that moved.
pub async fn moved_working_copies(
    before: &ReadonlyRepo,
    after: &ReadonlyRepo,
    skip: &str,
) -> Result<Vec<(WorkingCopy, WorkingCopy)>, RewriteError> {
    let was = before.view().wc_commit_ids();
    let mut names = Vec::new();
    for (name, id) in after.view().wc_commit_ids() {
        if name.as_str() != skip && was.get(name).is_some_and(|old| old != id) {
            names.push(name.as_str().to_owned());
        }
    }
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let mut moved = Vec::with_capacity(names.len());
    for name in descendants_first(after, &names).await? {
        let key = WorkspaceName::new(&name);
        let (Some(old), Some(new)) = (was.get(key), after.view().get_wc_commit_id(key)) else {
            continue;
        };
        moved.push((
            working_copy(before, &name, old).await?,
            working_copy(after, &name, new).await?,
        ));
    }
    Ok(moved)
}

impl Repo {
    /// Sets `commit`'s description to `text` ([`normalize_description`]d)
    /// in one operation recorded with `meta`, which this [`Repo`] adopts;
    /// `None`, writing nothing, when the description is already that.
    /// Descendants are rebased onto the new commit with their trees
    /// unchanged; bookmarks and working copies follow. The author stays;
    /// the committer is this repository's identity, now. The caller checks
    /// the commit with [`writable`] first.
    #[tracing::instrument(skip_all, fields(repo = %self.workspace_root().display(), commit_id = %commit))]
    pub async fn describe_commit(
        &mut self,
        commit: &CommitIdHex,
        text: &str,
        meta: &OpMeta,
    ) -> Result<Option<Described>, RewriteError> {
        self.describe_commit_with(commit, text, false, meta).await
    }

    /// [`Repo::describe_commit`], and with `reset_author` the author set to
    /// the committer (this repository's identity, now), as
    /// `jj describe --reset-author` does (#258); a reset always writes.
    #[tracing::instrument(skip_all, fields(repo = %self.workspace_root().display(), commit_id = %commit))]
    pub async fn describe_commit_with(
        &mut self,
        commit: &CommitIdHex,
        text: &str,
        reset_author: bool,
        meta: &OpMeta,
    ) -> Result<Option<Described>, RewriteError> {
        let text = normalize_description(text)?;
        let old = self.repo.store().get_commit_async(&commit.to_id()).await?;
        if old.description() == text && !reset_author {
            return Ok(None);
        }
        let mut tx = self.repo.start_transaction();
        let mut builder = tx.repo_mut().rewrite_commit(&old).set_description(text);
        if reset_author {
            let committer = builder.committer().clone();
            builder = builder.set_author(committer);
        }
        let new = builder.write().await?;
        tx.repo_mut().rebase_descendants().await?;
        self.repo = meta.commit(tx).await?;
        Ok(Some(Described {
            op_id: OperationIdHex::of(self.repo.op_id()),
            commit_id: CommitIdHex::of(new.id()),
        }))
    }

    /// Gives each of `workspaces` (jj names) whose working-copy commit is
    /// immutable (it has landed: on `trunk()`, on one of `destinations`, or
    /// under a tag) a new empty working-copy commit on it, as `jj new` does,
    /// in one operation recorded with `meta`, which this [`Repo`] adopts
    /// (issue #248). Names with no working-copy commit, or a mutable one,
    /// are skipped. Writes nothing when none moved and `meta` records no
    /// transition; with transitions the operation is written anyway, so
    /// they are recorded.
    #[tracing::instrument(skip_all, fields(repo = %self.workspace_root().display(), workspaces_count = workspaces.len()))]
    pub async fn start_on_landed(
        &mut self,
        workspaces: &[String],
        destinations: &Destinations,
        meta: &OpMeta,
    ) -> Result<StartedOnLanded, RewriteError> {
        let repo = std::sync::Arc::clone(&self.repo);
        let mut tx = repo.start_transaction();
        let mut started = Vec::new();
        for name in workspaces {
            let Some(id) = repo.view().get_wc_commit_id(WorkspaceName::new(name)) else {
                continue;
            };
            if revset::immutable_head(&repo, destinations, &CommitIdHex::of(id))
                .await?
                .is_none()
            {
                continue;
            }
            let commit = repo.store().get_commit_async(id).await?;
            tx.repo_mut()
                .check_out(WorkspaceNameBuf::from(name.as_str()), &commit)
                .await?;
            started.push((name.clone(), CommitIdHex::of(id)));
        }
        if started.is_empty() && meta.transitions.is_empty() {
            return Ok(StartedOnLanded {
                op_id: None,
                started,
            });
        }
        self.repo = meta.commit(tx).await?;
        Ok(StartedOnLanded {
            op_id: Some(OperationIdHex::of(self.repo.op_id())),
            started,
        })
    }

    /// `commit`'s description.
    pub async fn description_of(&self, commit: &CommitIdHex) -> Result<String, RewriteError> {
        let commit = self.repo.store().get_commit_async(&commit.to_id()).await?;
        Ok(commit.description().to_owned())
    }

    /// `commit`'s change id, read before a write hides the commit.
    pub async fn change_id_of(&self, commit: &CommitIdHex) -> Result<ChangeIdHex, RewriteError> {
        let commit = self.repo.store().get_commit_async(&commit.to_id()).await?;
        Ok(ChangeIdHex::of(commit.change_id()))
    }

    /// Abandons `commit` in one operation recorded with `meta`, which this
    /// [`Repo`] adopts. The caller checks the commit with [`writable`]
    /// first.
    ///
    /// When `commit`'s change has another visible commit that does not
    /// descend from it, this resolves the divergence: that commit (the
    /// newest by committer time, then by commit id, when there are several)
    /// takes over, as if `commit` had been rewritten into it. Descendants
    /// are rebased onto it, bookmarks move to it, and working copies edit
    /// it. Otherwise it is `jj abandon`: descendants are rebased onto the
    /// commit's parents, local bookmarks on it are deleted, and working
    /// copies on it share one new empty commit on its parents.
    #[tracing::instrument(skip_all, fields(repo = %self.workspace_root().display(), commit_id = %commit))]
    pub async fn abandon_commit(
        &mut self,
        commit: &CommitIdHex,
        meta: &OpMeta,
    ) -> Result<Abandoned, RewriteError> {
        let old = self.repo.store().get_commit_async(&commit.to_id()).await?;
        let successor = self.successor(&old).await?;
        let mut tx = self.repo.start_transaction();
        if let Some(successor) = &successor {
            tx.repo_mut()
                .set_rewritten_commit(old.id().clone(), successor.id().clone());
            tx.repo_mut().rebase_descendants().await?;
        } else {
            tx.repo_mut().record_abandoned_commit(&old);
            let options = RebaseOptions {
                rewrite_refs: RewriteRefsOptions {
                    delete_abandoned_bookmarks: true,
                },
                ..RebaseOptions::default()
            };
            tx.repo_mut()
                .rebase_descendants_with_options(&RevsetExpression::none(), &options, |_, _| {})
                .await?;
        }
        self.repo = meta.commit(tx).await?;
        Ok(Abandoned {
            op_id: OperationIdHex::of(self.repo.op_id()),
            successor: successor.map(|commit| CommitIdHex::of(commit.id())),
        })
    }

    /// The commit that takes `abandoned`'s place when its change is
    /// divergent: the change's other visible commits that do not descend
    /// from it, newest by committer time, then highest commit id.
    async fn successor(&self, abandoned: &Commit) -> Result<Option<Commit>, RewriteError> {
        let repo = &self.repo;
        let targets = repo
            .resolve_change_id(abandoned.change_id())
            .await
            .map_err(|error| RewriteError::Revision(RevisionError::Other(error.into())))?;
        let Some(targets) = targets else {
            return Ok(None);
        };
        let mut candidates = Vec::new();
        for (_, id) in targets.visible_with_offsets() {
            if id == abandoned.id() || repo.index().is_ancestor(abandoned.id(), id).await? {
                continue;
            }
            candidates.push(repo.store().get_commit_async(id).await?);
        }
        Ok(candidates.into_iter().max_by(|a, b| {
            let time = |commit: &Commit| commit.committer().timestamp.timestamp;
            time(a)
                .cmp(&time(b))
                .then_with(|| a.id().hex().cmp(&b.id().hex()))
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signoff_is_added_once() {
        let add = |text: &str| with_signoff(text, "A B", "a@b").unwrap();
        assert_eq!(add("Fix it"), "Fix it\n\nSigned-off-by: A B <a@b>\n");
        assert_eq!(
            add("Fix it\n\nBody text."),
            "Fix it\n\nBody text.\n\nSigned-off-by: A B <a@b>\n"
        );
        let trailed = "Fix it\n\nCo-Authored-By: C <c@d>\n";
        assert_eq!(
            add(trailed),
            "Fix it\n\nCo-Authored-By: C <c@d>\nSigned-off-by: A B <a@b>\n"
        );
        let signed = add(trailed);
        assert_eq!(add(&signed), signed);
        assert!(matches!(
            with_signoff("", "A B", "a@b"),
            Err(RewriteError::SignoffWithoutDescription)
        ));
    }

    #[test]
    fn descriptions_get_a_trailing_newline() {
        assert_eq!(normalize_description("msg").unwrap(), "msg\n");
        assert_eq!(normalize_description("msg\n").unwrap(), "msg\n");
        assert_eq!(normalize_description("").unwrap(), "");
        assert_eq!(
            normalize_description("two\n\nlines").unwrap(),
            "two\n\nlines\n"
        );
        assert!(matches!(
            normalize_description("a\0b"),
            Err(RewriteError::InvalidDescription)
        ));
    }
}
