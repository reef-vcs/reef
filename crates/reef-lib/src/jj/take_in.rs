//! What registering a registered repository takes in from git, for `reef repo register`
//! and `reef init`: a `HEAD` git moved, then its branches and tags, as `jj` does before a
//! command in a colocated repository. Every other import is
//! [`Repo::import_git_refs`](super::repo::Repo::import_git_refs).
//!
//! It runs under jj's lock on syncing with git, `.jj/repo/git_import_export.lock`: a `jj`
//! command moves `HEAD` and refs before it records the operation that says so. The order
//! is jj's: this lock, then the repository loaded at head, then a working copy's lock.

use std::path::{Path, PathBuf};
use std::time::Instant;

use jj_lib::git::{GitImportError, GitImportOptions, GitImportStats, GitRefKind, GitSettings};
use jj_lib::lock::FileLockError;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::RefTarget;
use jj_lib::ref_name::{GitRefName, RefNameBuf, RemoteRefSymbolBuf};
use jj_lib::repo::{MutableRepo, Repo as _};

use super::gc::{CHECKOUT_LOCK_WAIT, lock_as_jj, lock_checkout};
use super::git_tip::{Tip, reftable, tip};
use super::oplog::OpMeta;
use super::repo::{OpenError, Repo};
use crate::error::{Classify, ErrorKind, classify_by_source};

/// What [`Repo::take_in_git`] took in.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TakenIn {
    /// A `HEAD` git had moved.
    pub head: bool,
    /// Branches, the remotes' included.
    pub branches: usize,
    /// Tags.
    pub tags: usize,
    /// Commits git no longer reaches, which the import hid.
    pub abandoned_commits: usize,
    /// Branches and tags, by full git name, and a detached `HEAD`, whose commit git
    /// cannot read: left as jj had them, where jj would take them for deleted.
    pub unreadable: Vec<String>,
}

/// Failure to take in what git has.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TakeInError {
    /// A `jj` command is syncing with git.
    #[error(
        "a `jj` command is syncing {} with git: try again when it has finished",
        path.display()
    )]
    GitSyncBusy {
        /// The repository's `.jj/repo`.
        path: PathBuf,
    },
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
    /// One of jj's lock files could not be taken.
    #[error("failed to take a lock of jj's")]
    Lock(#[from] FileLockError),
    /// The repository could not be loaded at its newest operation.
    #[error("failed to reload the repository")]
    Reload(#[source] Box<OpenError>),
    /// Git's `HEAD` or refs could not be read, imported, or checked out.
    #[error("failed to take in what git holds")]
    Git {
        /// The git directory, for `git fsck`.
        git_dir: Option<PathBuf>,
        /// Why.
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
}

impl TakeInError {
    /// The command that names what git holds and cannot read, where reading it is what
    /// failed.
    pub fn fsck(&self) -> Option<[String; 3]> {
        let Self::Git {
            git_dir: Some(dir), ..
        } = self
        else {
            return None;
        };
        let dir = format!("--git-dir={}", dir.display());
        Some(["git".to_owned(), dir, "fsck".to_owned()])
    }

    fn in_git(self, dir: &Path) -> Self {
        match self {
            Self::Git { source, .. } => Self::Git {
                git_dir: Some(dir.to_owned()),
                source,
            },
            other => other,
        }
    }
}

impl Classify for TakeInError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::GitSyncBusy { .. } | Self::WorkingCopyBusy { .. } => ErrorKind::Unavailable,
            Self::Lock(error) => classify_by_source(error),
            Self::Reload(error) => error.kind(),
            Self::Git { source, .. } => classify_by_source(source.as_ref()),
        }
    }
}

fn git_error(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> TakeInError {
    TakeInError::Git {
        git_dir: None,
        source: error.into(),
    }
}

impl Repo {
    /// Takes in a `HEAD` git moved, then git's branches and tags. Unlike
    /// [`Repo::import_git_refs`] it keeps what the user's own workspaces are on too: `jj`
    /// snapshots them first, which this does not, so hiding a commit under one would
    /// leave its files stale. And a ref whose commit git cannot read stays where jj had it.
    ///
    /// # Errors
    ///
    /// [`TakeInError::GitSyncBusy`] or [`TakeInError::WorkingCopyBusy`] while another
    /// holds a lock for [`CHECKOUT_LOCK_WAIT`], or git or the repository cannot be read.
    /// Nothing is taken in where git keeps its refs as reftable.
    #[tracing::instrument(skip_all, fields(repo = %self.workspace_root().display()))]
    pub async fn take_in_git(
        &mut self,
        head: &OpMeta,
        refs: &OpMeta,
    ) -> Result<TakenIn, TakeInError> {
        // gix cannot read such refs, and a repository registered again must not fail
        // for it.
        let Ok(git) = jj_lib::git::get_git_repo(self.repo.store()) else {
            return Ok(TakenIn::default());
        };
        let git_dir = git.path().to_owned();
        // Opened afresh: the store's handle has the format it was opened with, and
        // after `git refs migrate` would find no branch and take each for deleted.
        let options = gix::open::Options::default().open_path_as_is(true);
        if gix::open_opts(&git_dir, options).is_ok_and(|now| reftable(&now)) {
            return Ok(TakenIn::default());
        }
        let path = self.repo_path().to_owned();
        let _sync = lock_as_jj(
            &path.join("git_import_export.lock"),
            &path,
            Instant::now() + CHECKOUT_LOCK_WAIT,
        )?
        .ok_or(TakeInError::GitSyncBusy { path })?;
        // The operation whose record of git's the import compares with.
        self.reload_if_moved()
            .await
            .map_err(|error| TakeInError::Reload(Box::new(error)))?;
        let (moved, unreadable_head) = self
            .take_in_head(head)
            .await
            .map_err(|error| error.in_git(&git_dir))?;
        let mut taken = self
            .take_in_refs(refs)
            .await
            .map_err(|error| error.in_git(&git_dir))?;
        taken.head = moved;
        taken.unreadable.extend(unreadable_head);
        tracing::info!(
            branch_count = taken.branches,
            tag_count = taken.tags,
            abandoned_count = taken.abandoned_commits,
            "git taken in"
        );
        Ok(taken)
    }

    /// Where git moved this workspace's `HEAD`, checks it out as `jj` does. Returns
    /// whether it did, and `HEAD`'s name if it is detached at a commit git cannot read.
    /// Nothing is done where this workspace's directory is no git worktree of the
    /// repository.
    async fn take_in_head(&mut self, meta: &OpMeta) -> Result<(bool, Option<String>), TakeInError> {
        let root = self.workspace.workspace_root().to_owned();
        let Ok(backend) = jj_lib::git::get_git_backend(self.repo.store()) else {
            return Ok((false, None));
        };
        let Ok(git) = backend.open_git_repo_at_workdir(&root) else {
            return Ok((false, None));
        };
        if let Ok(Some(head)) = git.try_find_reference("HEAD")
            && matches!(tip(&git, &head.inner.target), Tip::Unreadable { .. })
        {
            // jj would take it for unborn. A branch `HEAD` is on is reported as that
            // branch.
            let detached = head.target().try_id().is_some();
            return Ok((false, detached.then(|| "HEAD".to_owned())));
        }
        crate::jj::check_git_head_tree_names(&root).map_err(git_error)?;
        // Whether `HEAD` moved, from a transaction that is dropped.
        let name = self.workspace.workspace_name().to_owned();
        let mut tx = self.repo.start_transaction();
        jj_lib::git::import_head(tx.repo_mut(), &name, &root)
            .await
            .map_err(git_error)?;
        let moved = tx.repo().has_changes() && tx.repo().view().git_head(&name).is_present();
        drop(tx);
        if !moved {
            return Ok((false, None));
        }
        // Only a check-out needs the working copy. jj waits for its lock for as long as
        // it takes, which would hold the repository's thread: look first.
        let state = root.join(".jj").join("working_copy");
        if lock_checkout(&state, Instant::now() + CHECKOUT_LOCK_WAIT)?.is_none() {
            return Err(TakeInError::WorkingCopyBusy { path: root });
        }
        self.check_out_git_head(meta).await.map_err(git_error)?;
        Ok((true, None))
    }

    async fn take_in_refs(&mut self, meta: &OpMeta) -> Result<TakenIn, TakeInError> {
        let settings = GitSettings::from_settings(self.workspace.settings()).map_err(git_error)?;
        let options = GitImportOptions {
            abandon_unreachable_commits: settings.abandon_unreachable_commits,
            record_synthetic_predecessors: settings.record_synthetic_predecessors,
            remote_auto_track_bookmarks: std::collections::HashMap::new(),
        };
        let unreadable = self.unreadable_refs()?;
        let mut tx = self.repo.start_transaction();
        let stats = import_keeping_working_copies(tx.repo_mut(), &options, &unreadable)
            .await
            .map_err(git_error)?;
        let mut taken = TakenIn {
            unreadable: unreadable.into_iter().map(|left| left.name).collect(),
            ..TakenIn::default()
        };
        if !tx.repo().has_changes() {
            return Ok(taken);
        }
        taken.branches = stats.changed_remote_bookmarks.len();
        taken.tags = stats.changed_remote_tags.len();
        taken.abandoned_commits = stats.abandoned_commits.len();
        tx.repo_mut()
            .rebase_descendants()
            .await
            .map_err(git_error)?;
        self.repo = meta.commit(tx).await.map_err(git_error)?;
        Ok(taken)
    }

    /// The branches and tags whose commit git cannot read, among those git has moved: jj
    /// reads nothing of a ref that is where it recorded it. Walked as jj walks them, so
    /// that a broken ref anywhere else stops nothing.
    fn unreadable_refs(&self) -> Result<Vec<Unreadable>, TakeInError> {
        let Ok(git) = jj_lib::git::get_git_repo(self.repo.store()) else {
            return Ok(Vec::new());
        };
        let recorded = self.repo.view().git_refs();
        let references = git.references().map_err(git_error)?;
        let imported = references
            .local_branches()
            .map_err(git_error)?
            .chain(references.remote_branches().map_err(git_error)?)
            .chain(references.tags().map_err(git_error)?);
        let mut unreadable = Vec::new();
        for reference in imported {
            let reference = reference.map_err(git_error)?;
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

/// jj's import of every ref but `leave`, keeping every workspace's working-copy commit
/// and what it builds on, with the local tags [`Repo::import_git_refs`] pins its own with.
async fn import_keeping_working_copies(
    repo: &mut MutableRepo,
    options: &GitImportOptions,
    leave: &[Unreadable],
) -> Result<GitImportStats, GitImportError> {
    let pins: Vec<(RefNameBuf, RefTarget)> = repo
        .view()
        .wc_commit_ids()
        .iter()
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
