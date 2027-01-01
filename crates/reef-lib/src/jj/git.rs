//! Bringing a colocated repository's git refs into jj's view (R1.05).
//!
//! In a colocated repository, `git branch`, `git commit`, and `git fetch`
//! move git refs that jj sees only after importing them, as the `jj` CLI
//! does before every command. The daemon imports before it resolves a
//! revision a client names, so a branch made with git resolves as a
//! bookmark.
//!
//! Every import holds jj's lock on syncing with git,
//! `.jj/repo/git_import_export.lock`, which `jj` holds while it reads or
//! moves git's refs and `HEAD`: a `jj` command moves `HEAD` before it records
//! the operation that says so. The order is jj's: this lock, then the
//! repository loaded at head, then a working copy's lock.

use std::path::PathBuf;
use std::time::Instant;

use jj_lib::backend::BackendError;
use jj_lib::config::ConfigGetError;
use jj_lib::git::{GitImportError, GitImportOptions, GitImportStats, GitRefKind, GitSettings};
use jj_lib::lock::{FileLock, FileLockError};
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::RefTarget;
use jj_lib::ref_name::{GitRefName, RefNameBuf, RemoteRefSymbolBuf};
use jj_lib::repo::{MutableRepo, Repo as _};
use jj_lib::transaction::TransactionCommitError;

use super::gc::{CHECKOUT_LOCK_WAIT, lock_as_jj};
use super::git_tip::{Tip, tip};
use super::oplog::OpMeta;
use super::repo::{OpenError, OperationIdHex, Repo};
use super::workspace::REEF_WORKSPACE_PREFIX;
use crate::error::{Classify, ErrorKind, classify_by_source};

/// What [`Repo::import_git_refs`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportRefsOutcome {
    /// The operation recording the import, or `None` when git's refs
    /// already matched jj's view and nothing was written.
    pub op_id: Option<OperationIdHex>,
    /// Commits abandoned because git no longer reaches them and no Reef
    /// workspace is on them or builds on them.
    pub abandoned_commits: usize,
    /// Git refs that could not be imported, by full name.
    pub failed_refs: Vec<String>,
    /// Branches, the remotes' included, that the import changed.
    pub branches: usize,
    /// Tags that the import changed.
    pub tags: usize,
    /// Branches and tags, by full git name, and a detached `HEAD`, whose commit git
    /// cannot read: left as jj had them, where jj would take them for deleted.
    pub unreadable: Vec<String>,
}

/// Failure to import git refs.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ImportRefsError {
    /// The repository's `git.*` settings could not be read.
    #[error("invalid git settings")]
    Settings(#[from] ConfigGetError),
    /// Reading git's refs or the commits they point at failed.
    #[error("failed to import git refs")]
    Import(#[from] GitImportError),
    /// Rebasing descendants of abandoned commits failed.
    #[error("failed to rebase descendants")]
    Backend(#[from] BackendError),
    /// The operation could not be committed.
    #[error("failed to commit the import operation")]
    Commit(#[from] TransactionCommitError),
    /// Git's `HEAD` could not be read or checked out.
    #[error("failed to import git's HEAD")]
    Head(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// A `jj` command, or a migration check, holds the working copy.
    #[error(
        "the working copy of {} is locked by a `jj` command or a migration check: try again \
         when it has finished",
        path.display()
    )]
    WorkingCopyBusy {
        /// The workspace's root.
        path: PathBuf,
    },
    /// A `jj` command is syncing with git.
    #[error(
        "a `jj` command is syncing {} with git: try again when it has finished",
        path.display()
    )]
    GitSyncBusy {
        /// The repository's `.jj/repo`.
        path: PathBuf,
    },
    /// jj's lock on syncing with git could not be taken.
    #[error("failed to lock the repository against other git imports")]
    Lock(#[from] FileLockError),
    /// Git's refs could not be listed.
    #[error("failed to read git's refs")]
    Refs(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// The repository could not be loaded at its newest operation.
    #[error("failed to reload the repository")]
    Reload(#[source] Box<OpenError>),
}

impl Classify for ImportRefsError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::Settings(_) | Self::Import(GitImportError::UnexpectedBackend(_)) => {
                ErrorKind::InvalidArgument
            }
            Self::Import(error) => classify_by_source(error),
            Self::Backend(error) => classify_by_source(error),
            Self::Commit(error) => classify_by_source(error),
            Self::Head(error) | Self::Refs(error) => classify_by_source(error.as_ref()),
            Self::WorkingCopyBusy { .. } | Self::GitSyncBusy { .. } => ErrorKind::Unavailable,
            Self::Lock(error) => classify_by_source(error),
            Self::Reload(error) => error.kind(),
        }
    }
}

impl Repo {
    /// Imports the git repository's refs into jj's view in a transaction
    /// recorded with `meta`, committed only if it changes anything,
    /// and adopts the new operation, as the `jj` CLI does before each
    /// command in a colocated repository. Local branches become local
    /// bookmarks; remote-tracking bookmarks are not auto-tracked. A commit
    /// git no longer reaches is abandoned unless a Reef workspace is on it or
    /// builds on it. Only meaningful for a repository with a git store (see
    /// [`Repo::is_colocated`]); otherwise [`ImportRefsError::Import`] with
    /// an unexpected-backend error.
    ///
    /// # Errors
    ///
    /// [`ImportRefsError::GitSyncBusy`] while a `jj` command holds the lock
    /// for [`CHECKOUT_LOCK_WAIT`]: it imports the refs itself.
    #[tracing::instrument(skip_all, fields(repo = %self.workspace_root().display()))]
    pub async fn import_git_refs(
        &mut self,
        meta: &OpMeta,
    ) -> Result<ImportRefsOutcome, ImportRefsError> {
        let _sync = self.lock_git_sync().await?;
        self.import_git_refs_locked(meta, Keep::ReefWorkspaces)
            .await
    }

    /// Takes in what git has that jj's view lacks, under one hold of the
    /// lock: a `HEAD` git moved ([`Repo::import_git_head`]), then its refs
    /// ([`Repo::import_git_refs`]), as `jj` does. Returns whether `HEAD` was
    /// taken in, and what the import of the refs did. It also keeps what the
    /// user's own workspaces are on: `jj` snapshots them first, which this
    /// does not, so hiding a commit under one would leave its files stale.
    ///
    /// # Errors
    ///
    /// As those two.
    pub async fn take_in_git(
        &mut self,
        head: &OpMeta,
        refs: &OpMeta,
    ) -> Result<(bool, ImportRefsOutcome), ImportRefsError> {
        let _sync = self.lock_git_sync().await?;
        let (moved, unreadable_head) = self.import_git_head(head).await?;
        let mut refs = self
            .import_git_refs_locked(refs, Keep::EveryWorkspace)
            .await?;
        refs.unreadable.extend(unreadable_head);
        Ok((moved, refs))
    }

    /// jj's lock on syncing with git, with the repository then at its newest
    /// operation, which is the one whose refs git's are compared with.
    async fn lock_git_sync(&mut self) -> Result<FileLock, ImportRefsError> {
        let path = self.repo_path().to_owned();
        let lock = lock_as_jj(
            &path.join("git_import_export.lock"),
            &path,
            Instant::now() + CHECKOUT_LOCK_WAIT,
        )?
        .ok_or(ImportRefsError::GitSyncBusy { path })?;
        self.reload_if_moved()
            .await
            .map_err(|error| ImportRefsError::Reload(Box::new(error)))?;
        Ok(lock)
    }

    async fn import_git_refs_locked(
        &mut self,
        meta: &OpMeta,
        keep: Keep,
    ) -> Result<ImportRefsOutcome, ImportRefsError> {
        let outcome = self
            .import_git_refs_unlogged(meta, keep)
            .await
            .inspect_err(|error| crate::log_failure!(error))?;
        if let Some(op_id) = &outcome.op_id {
            tracing::info!(
                %op_id,
                abandoned_count = outcome.abandoned_commits,
                "git refs imported"
            );
        }
        if !outcome.failed_refs.is_empty() {
            tracing::warn!(
                failed_ref_count = outcome.failed_refs.len(),
                "some git refs could not be imported; ImportRefsOutcome::failed_refs names them"
            );
        }
        Ok(outcome)
    }

    async fn import_git_refs_unlogged(
        &mut self,
        meta: &OpMeta,
        keep: Keep,
    ) -> Result<ImportRefsOutcome, ImportRefsError> {
        let git_settings = GitSettings::from_settings(self.workspace.settings())?;
        let options = GitImportOptions {
            abandon_unreachable_commits: git_settings.abandon_unreachable_commits,
            record_synthetic_predecessors: git_settings.record_synthetic_predecessors,
            remote_auto_track_bookmarks: std::collections::HashMap::new(),
        };
        let mut tx = self.repo.start_transaction();
        let unreadable = self.unreadable_refs()?;
        let stats = import_pinning_workspaces(tx.repo_mut(), &options, keep, &unreadable).await?;
        let branches = stats.changed_remote_bookmarks.len();
        let tags = stats.changed_remote_tags.len();
        let failed_refs = stats
            .failed_ref_names
            .iter()
            .map(ToString::to_string)
            .collect();
        if !tx.repo().has_changes() {
            return Ok(ImportRefsOutcome {
                op_id: None,
                abandoned_commits: 0,
                failed_refs,
                branches: 0,
                tags: 0,
                unreadable: names(unreadable),
            });
        }
        tx.repo_mut().rebase_descendants().await?;
        self.repo = meta.commit(tx).await?;
        Ok(ImportRefsOutcome {
            op_id: Some(OperationIdHex::of(self.repo.op_id())),
            abandoned_commits: stats.abandoned_commits.len(),
            failed_refs,
            branches,
            tags,
            unreadable: names(unreadable),
        })
    }

    /// The refs jj imports whose commit git cannot read, among those git has moved: jj
    /// reads nothing of a ref that is where it recorded it.
    fn unreadable_refs(&self) -> Result<Vec<Unreadable>, ImportRefsError> {
        let Ok(git) = jj_lib::git::get_git_repo(self.repo.store()) else {
            return Ok(Vec::new());
        };
        let recorded = self.repo.view().git_refs();
        let references = git
            .references()
            .map_err(|error| ImportRefsError::Refs(Box::new(error)))?;
        let mut unreadable = Vec::new();
        let all = references
            .all()
            .map_err(|error| ImportRefsError::Refs(Box::new(error)))?;
        for reference in all {
            let reference = reference.map_err(|error| ImportRefsError::Refs(error.into()))?;
            let Ok(name) = std::str::from_utf8(reference.name().as_bstr()) else {
                continue;
            };
            let Some((kind, symbol)) = jj_lib::git::parse_git_ref(GitRefName::new(name)) else {
                continue;
            };
            let known = recorded
                .get(GitRefName::new(name))
                .and_then(|target| target.as_normal());
            let unmoved = reference
                .target()
                .try_id()
                .zip(known)
                .is_some_and(|(id, known)| id.as_bytes() == known.as_bytes());
            if !unmoved && matches!(tip(&git, &reference.inner.target), Tip::Unreadable { .. }) {
                unreadable.push(Unreadable {
                    name: name.to_owned(),
                    kind,
                    symbol: symbol.to_owned(),
                });
            }
        }
        Ok(unreadable)
    }
}

/// A ref left out of an import, as its name and as jj's filter knows it.
struct Unreadable {
    name: String,
    kind: GitRefKind,
    symbol: RemoteRefSymbolBuf,
}

fn names(unreadable: Vec<Unreadable>) -> Vec<String> {
    unreadable.into_iter().map(|left| left.name).collect()
}

/// Whose working-copy commits, and what they build on, an import keeps.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Keep {
    /// Reef's own workspaces': agents'.
    ReefWorkspaces,
    /// The user's too.
    EveryWorkspace,
}

/// jj's `import_refs` never abandons a commit that a local tag reaches
/// (`pinned_commit_ids` in jj-lib's `git.rs`). The pin names contain `:`,
/// which no git ref name can hold, so an imported git tag cannot overwrite one.
async fn import_pinning_workspaces(
    repo: &mut MutableRepo,
    options: &GitImportOptions,
    keep: Keep,
    leave: &[Unreadable],
) -> Result<GitImportStats, GitImportError> {
    let pins: Vec<(RefNameBuf, RefTarget)> = repo
        .view()
        .wc_commit_ids()
        .iter()
        .filter(|(workspace, _)| {
            keep == Keep::EveryWorkspace || workspace.as_str().starts_with(REEF_WORKSPACE_PREFIX)
        })
        .map(|(workspace, commit)| {
            (
                format!("reef:pin:{}", workspace.as_str()).into(),
                RefTarget::normal(commit.clone()),
            )
        })
        .collect();
    let restore: Vec<(RefNameBuf, RefTarget)> = pins
        .into_iter()
        .map(|(name, pin)| {
            let before = repo.get_local_tag(&name).clone();
            repo.set_local_tag_target(&name, pin);
            (name, before)
        })
        .collect();
    let stats = jj_lib::git::import_some_refs(repo, options, |kind, symbol| {
        !leave
            .iter()
            .any(|left| left.kind == kind && left.symbol.as_ref() == symbol)
    })
    .await;
    for (name, before) in restore {
        repo.set_local_tag_target(&name, before);
    }
    stats
}

impl Repo {
    /// The branch the git remote `remote` names as its default: the target
    /// of `refs/remotes/<remote>/HEAD`, which `git clone` sets, without the
    /// `refs/remotes/<remote>/` prefix (`main`). `None` if the repository has
    /// no git store, the ref is missing or not symbolic, or reading it fails
    /// (logged at `warn`): a default to try, never an error.
    pub fn git_remote_head(&self, remote: &str) -> Option<String> {
        remote_head(self.repo.store(), remote)
    }
}

/// [`Repo::git_remote_head`] over a store, so a read at any operation can
/// find it (R2.02's `trunk()`).
pub(crate) fn remote_head(store: &jj_lib::store::Store, remote: &str) -> Option<String> {
    let git = jj_lib::git::get_git_repo(store).ok()?;
    let name = format!("refs/remotes/{remote}/HEAD");
    let reference = match git.try_find_reference(name.as_str()) {
        Ok(reference) => reference?,
        Err(error) => {
            tracing::warn!(
                error = %crate::error::ErrorChain(&error),
                "cannot read {name}; not using it as a default"
            );
            return None;
        }
    };
    let gix::refs::TargetRef::Symbolic(target) = reference.target() else {
        return None;
    };
    let prefix = format!("refs/remotes/{remote}/");
    let branch = target.as_bstr().strip_prefix(prefix.as_bytes())?;
    std::str::from_utf8(branch).ok().map(str::to_owned)
}
