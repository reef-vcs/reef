//! Opening a jj workspace and reading its current state.

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Instant;

use jj_lib::backend::{Backend as _, BackendError, SymlinkId};
use jj_lib::commit::Commit;
use jj_lib::default_backend_factories::{
    default_submodule_store_initializer, default_working_copy_factories,
    default_working_copy_factory, default_workspace_loader_factory,
};
use jj_lib::object_id::ObjectId as _;
use jj_lib::ref_name::WorkspaceName;
use jj_lib::repo::{
    BackendInitializer, IndexStoreInitializer, OpHeadsStoreInitializer, OpStoreInitializer,
    ReadonlyRepo, Repo as _, RepoLoaderError, WorkspaceStoreInitializer,
};
use jj_lib::repo_path::RepoPath;
use jj_lib::settings::UserSettings;
use jj_lib::store::Store;
use jj_lib::workspace::{Workspace, WorkspaceInitError, WorkspaceLoadError};
use reef_pack::ObjectCache;

use super::factories::{BackendKind, NoSources, store_factories};
use super::fence::{ReefIndexStore, ReefOpHeadsStore, ReefOpStore, ReefWorkspaceStore};
use super::gc::{CHECKOUT_LOCK_WAIT, lock_checkout};
use super::git::ImportRefsError;
use super::git_tip::{Tip, tip};
use super::oplog::{IMPORT_GIT_HEAD, OpKind, OpMeta};
use super::reef_backend::ReefBackend;
use crate::error::{Classify, ErrorKind, classify_by_source};

macro_rules! hex_id {
    ($(#[$doc:meta])* $name:ident, $what:literal) => {
        $(#[$doc])*
        #[derive(
            Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
        )]
        #[serde(into = "String", try_from = "String")]
        pub struct $name(String);

        impl $name {
            /// The id as a hex string.
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl From<$name> for String {
            fn from(id: $name) -> String {
                id.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = ParseHexIdError;

            fn try_from(text: String) -> Result<Self, Self::Error> {
                text.parse()
            }
        }

        impl FromStr for $name {
            type Err = ParseHexIdError;

            /// Accepts a non-empty, even number of lowercase hex digits, the
            /// form [`Display`](fmt::Display) writes. The length depends on
            /// the backend (ADR 0011), so it is not checked here.
            fn from_str(text: &str) -> Result<Self, Self::Err> {
                let valid = !text.is_empty()
                    && text.len() % 2 == 0
                    && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
                if valid {
                    Ok(Self(text.to_owned()))
                } else {
                    Err(ParseHexIdError {
                        what: $what,
                        text: text.to_owned(),
                    })
                }
            }
        }
    };
}

hex_id!(
    /// An operation id, in the lowercase hex jj prints.
    OperationIdHex,
    "operation"
);
hex_id!(
    /// A commit id, in lowercase hex. With the git backend this is the git
    /// commit hash.
    CommitIdHex,
    "commit"
);
hex_id!(
    /// A change id, in lowercase hex like the other ids. `jj log` shows
    /// change ids in "reverse hex" instead; [`ChangeIdHex::reverse_hex`]
    /// converts.
    ChangeIdHex,
    "change"
);

/// Text that is not an id of the expected kind in lowercase hex.
#[derive(Debug, thiserror::Error)]
#[error("{text:?} is not a valid {what} id")]
pub struct ParseHexIdError {
    /// The kind of id expected: `operation`, `commit`, or `change`.
    pub what: &'static str,
    /// The rejected text.
    pub text: String,
}

impl Classify for ParseHexIdError {
    fn kind(&self) -> ErrorKind {
        ErrorKind::InvalidArgument
    }
}

impl OperationIdHex {
    pub(crate) fn of(id: &jj_lib::op_store::OperationId) -> Self {
        Self(id.hex())
    }

    /// The id as jj-lib's type. The text is valid hex by construction, so
    /// the empty fallback is never taken.
    pub(crate) fn to_id(&self) -> jj_lib::op_store::OperationId {
        jj_lib::op_store::OperationId::try_from_hex(&self.0)
            .unwrap_or_else(|| jj_lib::op_store::OperationId::new(Vec::new()))
    }
}

impl CommitIdHex {
    pub(crate) fn of(id: &jj_lib::backend::CommitId) -> Self {
        Self(id.hex())
    }

    /// A commit id from its bytes, as git's object ids are.
    pub(crate) fn try_of_bytes(bytes: &[u8]) -> Option<Self> {
        (!bytes.is_empty()).then(|| Self(jj_lib::backend::CommitId::new(bytes.to_vec()).hex()))
    }

    /// The first 12 digits, as Reef's operation descriptions name commits.
    pub fn short(&self) -> &str {
        self.0.get(..12).unwrap_or(&self.0)
    }

    /// The id as jj-lib's type. The text is valid hex by construction, so
    /// the empty fallback is never taken.
    pub(crate) fn to_id(&self) -> jj_lib::backend::CommitId {
        jj_lib::backend::CommitId::try_from_hex(&self.0)
            .unwrap_or_else(|| jj_lib::backend::CommitId::new(Vec::new()))
    }
}

impl ChangeIdHex {
    pub(crate) fn of(id: &jj_lib::backend::ChangeId) -> Self {
        Self(id.hex())
    }

    /// The id as jj-lib's type. The text is valid hex by construction, so
    /// the empty fallback is never taken.
    pub(crate) fn to_id(&self) -> jj_lib::backend::ChangeId {
        jj_lib::backend::ChangeId::try_from_hex(&self.0)
            .unwrap_or_else(|| jj_lib::backend::ChangeId::new(Vec::new()))
    }

    /// The change id in jj's "reverse hex", the spelling `jj log` shows
    /// humans: the digits `0` to `f` become the letters `z` to `k`.
    pub fn reverse_hex(&self) -> String {
        self.0
            .bytes()
            .map(|digit| match digit {
                b'0'..=b'9' => char::from(b'z' - (digit - b'0')),
                b'a'..=b'f' => char::from(b'p' - (digit - b'a')),
                other => char::from(other),
            })
            .collect()
    }
}

/// One head commit of the repository view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangeSummary {
    /// The change the commit belongs to.
    pub change_id: ChangeIdHex,
    /// The commit itself.
    pub commit_id: CommitIdHex,
    /// The full commit description.
    pub description: String,
    /// Whether this commit is the working-copy commit of this workspace.
    pub is_wc: bool,
}

/// Failure to open or reload a jj repository.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum OpenError {
    /// Neither the path nor any of its ancestors contains a `.jj` directory.
    #[error("no jj repository at {0} or any parent directory")]
    NotAJjRepo(PathBuf),
    /// A relative path could not be made absolute because the current
    /// directory is unavailable.
    #[error("failed to resolve {path} against the current directory")]
    CurrentDir {
        /// The path as given.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: std::io::Error,
    },
    /// The workspace exists but could not be loaded.
    #[error("failed to load the jj workspace")]
    Load(#[from] WorkspaceLoadError),
    /// The repository could not be loaded at its head operation.
    #[error("failed to load the jj repository")]
    Repo(#[from] RepoLoaderError),
}

/// Failure to create a jj repository.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum InitError {
    /// The repository could not be created.
    #[error("failed to create the jj repository")]
    Init(#[from] WorkspaceInitError),
    /// The directory has no `.git` (R1.25).
    #[error("{} is not a git repository: it has no .git directory", .0.display())]
    NotAGitRepo(PathBuf),
    /// The directory's `.git` is a file: a git worktree or submodule
    /// checkout, whose repository lives elsewhere (R1.25).
    #[error("{} is a git worktree or submodule: its .git is a file", .0.display())]
    GitFile(PathBuf),
    /// git's HEAD could not be imported, or the working-copy commit moved
    /// onto it.
    #[error("failed to check out git's HEAD")]
    Head(#[source] Box<dyn std::error::Error + Send + Sync>),
}

/// Failure to read a commit from the store.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ReadError {
    /// The view has no working-copy commit for this workspace.
    #[error("workspace {0} has no working-copy commit")]
    NoWorkingCopyCommit(String),
    /// The backend failed to read a commit.
    #[error("failed to read a commit")]
    Backend(#[from] BackendError),
}

/// Which object backend a store uses, read from the loaded backend (ADR 0128
/// decision 6). Every caller that used to ask "is this git" branches once on
/// this.
pub(crate) fn backend_kind_of(store: &Store) -> BackendKind {
    if store.backend_impl::<ReefBackend>().is_some() {
        BackendKind::Reef
    } else {
        BackendKind::Git
    }
}

/// [`Repo::reread_packs`]. gix answers "exists" from the pack indexes it
/// has loaded, and lists `objects/pack` again only when a lookup misses.
/// This looks up an id no object has, through the handle the backend
/// writes with. A Reef backend has no gix pack cache: its cache looks rows
/// up in SQLite on every read.
pub(crate) async fn reread_packs(store: &Store) -> Result<(), BackendError> {
    let git = match backend_kind_of(store) {
        BackendKind::Reef => return Ok(()),
        BackendKind::Git => match jj_lib::git::get_git_backend(store) {
            Ok(git) => git,
            Err(_) => return Ok(()),
        },
    };
    let no_object = SymlinkId::new(vec![0xff; git.commit_id_length()]);
    match git.read_symlink(RepoPath::root(), &no_object).await {
        Ok(_) | Err(BackendError::ObjectNotFound { .. }) => Ok(()),
        Err(error) => Err(error),
    }
}

impl Classify for OpenError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::NotAJjRepo(_)
            | Self::Load(
                WorkspaceLoadError::NoWorkspaceHere(_) | WorkspaceLoadError::RepoDoesNotExist(_),
            ) => ErrorKind::NotFound,
            Self::CurrentDir { .. } => ErrorKind::Io,
            Self::Load(error) => classify_by_source(error),
            Self::Repo(error) => classify_by_source(error),
        }
    }
}

impl Classify for InitError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::Init(WorkspaceInitError::DestinationExists(_)) => ErrorKind::AlreadyExists,
            Self::Init(error) => classify_by_source(error),
            Self::NotAGitRepo(_) | Self::GitFile(_) => ErrorKind::InvalidArgument,
            Self::Head(error) => classify_by_source(&**error),
        }
    }
}

impl Classify for ReadError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::NoWorkingCopyCommit(_) => ErrorKind::NotFound,
            Self::Backend(error) => classify_by_source(error),
        }
    }
}

/// An open jj workspace and its repository, loaded at some operation.
pub struct Repo {
    pub(crate) workspace: Workspace,
    pub(crate) repo: Arc<ReadonlyRepo>,
}

impl Repo {
    /// Opens the jj workspace containing `path`, searching parent directories
    /// for `.jj` the way the `jj` CLI does, and loads the repository at its
    /// head operation. Divergent operation heads are merged on load. A
    /// relative `path` is resolved against the current directory.
    #[tracing::instrument(skip_all, fields(path = %path.display()))]
    pub async fn open(path: &Path, settings: &UserSettings) -> Result<Self, OpenError> {
        let repo = Self::open_unlogged(path, settings)
            .await
            .inspect_err(|error| crate::log_failure!(error))?;
        tracing::debug!(
            repo = %repo.workspace_root().display(),
            op_id = %repo.op_id(),
            "repository opened"
        );
        Ok(repo)
    }

    /// Creates a jj repository backed by an internal git store (in
    /// `.jj/repo/store/git`, with SHA-1 object ids) in the existing directory
    /// `path`, with one empty working-copy commit, and opens it. Files already
    /// in `path` are not snapshotted.
    #[tracing::instrument(skip_all, fields(path = %path.display()))]
    pub async fn init_internal_git(
        path: &Path,
        settings: &UserSettings,
    ) -> Result<Self, InitError> {
        let (workspace, repo) = Workspace::init_internal_git(
            settings,
            path,
            WorkspaceName::DEFAULT,
            gix::hash::Kind::Sha1,
        )
        .await
        .map_err(InitError::from)
        .inspect_err(|error| crate::log_failure!(error))?;
        let repo = Self { workspace, repo };
        tracing::info!(
            repo = %repo.workspace_root().display(),
            op_id = %repo.op_id(),
            "repository created"
        );
        Ok(repo)
    }

    /// Creates a jj repository with [`ReefBackend`] (`.jj/repo/store/reef`, 32-byte
    /// BLAKE3 object ids) in the existing directory `path`, with one empty
    /// working-copy commit, and opens it. Files already in `path` are not
    /// snapshotted. There is no remote source yet (ADR 0128 decision 13, R4.03
    /// PR 6 is local only).
    #[tracing::instrument(skip_all, fields(path = %path.display()))]
    pub async fn init_reef(path: &Path, settings: &UserSettings) -> Result<Self, InitError> {
        let backend_initializer: &BackendInitializer<'_> = &|_settings, store_path| {
            Ok(Box::new(ReefBackend::init(store_path, None)?) as Box<dyn jj_lib::backend::Backend>)
        };
        let signer = jj_lib::signing_factory::signer_from_settings(settings)
            .map_err(WorkspaceInitError::from)?;
        let op_store_initializer: &OpStoreInitializer<'_> = &|_settings, store_path, root_data| {
            Ok(Box::new(ReefOpStore::init(store_path, root_data)?))
        };
        let op_heads_initializer: &OpHeadsStoreInitializer<'_> =
            &|_settings, store_path, root_op_id| {
                Ok(Box::new(ReefOpHeadsStore::init(store_path, root_op_id)?))
            };
        let workspace_store_initializer: &WorkspaceStoreInitializer<'_> =
            &|_settings, store_path| Ok(Box::new(ReefWorkspaceStore::init(store_path)?));
        let index_initializer: &IndexStoreInitializer<'_> =
            &|_settings, store_path| Ok(Box::new(ReefIndexStore::init(store_path)?));
        let (workspace, repo) = Workspace::init_with_factories(
            settings,
            path,
            WorkspaceName::DEFAULT,
            backend_initializer,
            signer,
            workspace_store_initializer,
            op_store_initializer,
            op_heads_initializer,
            index_initializer,
            default_submodule_store_initializer(),
            &*default_working_copy_factory(),
        )
        .await
        .map_err(InitError::from)
        .inspect_err(|error| crate::log_failure!(error))?;
        let repo = Self { workspace, repo };
        tracing::info!(
            repo = %repo.workspace_root().display(),
            op_id = %repo.op_id(),
            "repository created"
        );
        Ok(repo)
    }

    /// Creates a jj repository colocated with a new git repository at
    /// `path/.git` (git and jj share the working copy, as `jj git init
    /// --colocate` does), in the existing directory `path`, with one empty
    /// working-copy commit, and opens it. Files already in `path` are not
    /// snapshotted.
    #[tracing::instrument(skip_all, fields(path = %path.display()))]
    pub async fn init_colocated_git(
        path: &Path,
        settings: &UserSettings,
    ) -> Result<Self, InitError> {
        let (workspace, repo) = Workspace::init_colocated_git(
            settings,
            path,
            WorkspaceName::DEFAULT,
            gix::hash::Kind::Sha1,
        )
        .await
        .map_err(InitError::from)
        .inspect_err(|error| crate::log_failure!(error))?;
        let repo = Self { workspace, repo };
        tracing::info!(
            repo = %repo.workspace_root().display(),
            op_id = %repo.op_id(),
            "colocated repository created"
        );
        Ok(repo)
    }

    /// Creates the jj side of a colocated repository in the existing git
    /// repository at `root` (`root/.git` must be a directory), with one empty
    /// working-copy commit on top of git's HEAD, and opens it. The equivalent
    /// of `jj git init --colocate` in a checkout that already has `.git`
    /// (R1.25). The working-copy state records HEAD's tree without reading
    /// the files, so jj's next snapshot of `root` rehashes them. With an
    /// unborn HEAD the working-copy commit stays on the root commit. If a
    /// step fails, the `.jj` directory it made is removed.
    ///
    /// The check-out is one operation, `import git head`, of kind
    /// [`OpKind::Other`], with `agent` as its `reef.agent` (R2.03).
    #[tracing::instrument(skip_all, fields(path = %root.display()))]
    pub async fn init_in_git_repo(
        root: &Path,
        settings: &UserSettings,
        agent: Option<&str>,
    ) -> Result<Self, InitError> {
        let dot_git = root.join(".git");
        if !dot_git.is_dir() {
            let error = if dot_git.exists() {
                InitError::GitFile(root.to_owned())
            } else {
                InitError::NotAGitRepo(root.to_owned())
            };
            crate::log_failure!(&error);
            return Err(error);
        }
        let (workspace, repo) =
            Workspace::init_external_git(settings, root, WorkspaceName::DEFAULT, &dot_git)
                .await
                .map_err(InitError::from)
                .inspect_err(|error| crate::log_failure!(error))?;
        let mut repo = Self { workspace, repo };
        let mut meta = OpMeta::new(OpKind::Other, IMPORT_GIT_HEAD);
        meta.agent = agent.map(str::to_owned);
        if let Err(failed) = repo.check_out_git_head(&meta).await {
            let source = match failed {
                ImportRefsError::Head(source) => source,
                other => Box::new(other),
            };
            drop(repo);
            // jj-lib removes `.jj` when one of its own steps fails; so does this.
            std::fs::remove_dir_all(root.join(".jj")).ok();
            let error = InitError::Head(source);
            crate::log_failure!(&error);
            return Err(error);
        }
        tracing::info!(
            repo = %repo.workspace_root().display(),
            op_id = %repo.op_id(),
            "repository created alongside git"
        );
        Ok(repo)
    }

    /// Takes in git's `HEAD` where git moved it, as `jj` does before a command in a
    /// colocated workspace: a new empty change on it becomes the working-copy commit, and
    /// its tree the working-copy state, with no file written. Returns whether jj's record
    /// changed, and `HEAD`'s name if it is detached at a commit git cannot read. Nothing
    /// is done where this workspace's directory is no git worktree of the repository, or
    /// `HEAD`'s commit cannot be read, which jj would take for an unborn one.
    ///
    /// # Errors
    ///
    /// [`ImportRefsError::WorkingCopyBusy`] while something else holds the working copy, or
    /// [`ImportRefsError::Head`].
    #[tracing::instrument(skip_all, fields(repo = %self.workspace_root().display()))]
    pub(super) async fn import_git_head(
        &mut self,
        meta: &OpMeta,
    ) -> Result<(bool, Option<String>), ImportRefsError> {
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
            // A branch `HEAD` is on is reported as that branch.
            let detached = head.target().try_id().is_some();
            return Ok((false, detached.then(|| "HEAD".to_owned())));
        }
        crate::jj::check_git_head_tree_names(&root)
            .map_err(|error| ImportRefsError::Head(Box::new(error)))?;
        let moved = self
            .check_out_git_head(meta)
            .await
            .inspect_err(|error| crate::log_failure!(error))?;
        Ok((moved, None))
    }

    /// Moves this workspace's working-copy commit onto a new empty change
    /// on git's HEAD and records HEAD's tree as the working-copy state, as
    /// `jj git init --colocate` does. Nothing is written for an unborn HEAD,
    /// or for one jj has on record.
    async fn check_out_git_head(&mut self, meta: &OpMeta) -> Result<bool, ImportRefsError> {
        let failed = |error: Box<dyn std::error::Error + Send + Sync>| ImportRefsError::Head(error);
        let name = self.workspace.workspace_name().to_owned();
        let root = self.workspace.workspace_root().to_owned();
        let mut tx = self.repo.start_transaction();
        jj_lib::git::import_head(tx.repo_mut(), &name, &root)
            .await
            .map_err(|error| failed(error.into()))?;
        if !tx.repo().has_changes() {
            return Ok(false);
        }
        let Some(head_id) = tx.repo().view().git_head(&name).as_normal().cloned() else {
            // HEAD is unborn now: jj records that, and leaves the working copy.
            self.repo = meta
                .commit(tx)
                .await
                .map_err(|error| failed(error.into()))?;
            return Ok(true);
        };
        let head = tx.repo().store().get_commit_async(&head_id).await;
        let head = head.map_err(|error| failed(error.into()))?;
        let wc_commit = tx.repo_mut().check_out(name, &head).await;
        let wc_commit = wc_commit.map_err(|error| failed(error.into()))?;
        let rebased = tx.repo_mut().rebase_descendants().await;
        rebased.map_err(|error| failed(error.into()))?;
        // Only a check-out needs the working copy. jj waits for its lock for as long
        // as it takes, which would hold the repository's thread: look first.
        let state = root.join(".jj").join("working_copy");
        let free = lock_checkout(&state, Instant::now() + CHECKOUT_LOCK_WAIT)
            .map_err(|error| failed(error.into()))?;
        if free.is_none() {
            return Err(ImportRefsError::WorkingCopyBusy { path: root });
        }
        drop(free);
        // Working copy first, as jj does: the lock is held from the reset
        // until the state names the new operation.
        let locked = self.workspace.start_working_copy_mutation().await;
        let mut locked = locked.map_err(|error| failed(error.into()))?;
        let reset = locked.locked_wc().reset(&wc_commit).await;
        reset.map_err(|error| failed(error.into()))?;
        self.repo = meta
            .commit(tx)
            .await
            .map_err(|error| failed(error.into()))?;
        let finished = locked.finish(self.repo.op_id().clone()).await;
        finished.map_err(|error| failed(error.into()))?;
        Ok(true)
    }

    /// Whether the repository's store is a git repository at
    /// `<workspace root>/.git`, shared with git's own working copy: a
    /// colocated repository, whose git refs [`Repo::import_git_refs`] brings
    /// into jj's view.
    pub fn is_colocated(&self) -> bool {
        match self.backend_kind() {
            BackendKind::Reef => false,
            BackendKind::Git => {
                let Ok(git_backend) = jj_lib::git::get_git_backend(self.repo.store()) else {
                    return false;
                };
                let dot_git = self.workspace_root().join(".git");
                match (
                    std::fs::canonicalize(git_backend.git_repo_path()),
                    std::fs::canonicalize(&dot_git),
                ) {
                    (Ok(store), Ok(dot_git)) => store == dot_git,
                    _ => false,
                }
            }
        }
    }

    /// Makes the store forget the packs another process's `git gc`
    /// deleted, so that it writes an object they held, not skips it
    /// (#318). Every [`Repo`] on this store is covered. Call it before
    /// writing; [`Repo::begin_snapshot`] does.
    pub async fn reread_packs(&self) -> Result<(), BackendError> {
        reread_packs(self.repo.store()).await
    }

    pub(crate) async fn open_unlogged(
        path: &Path,
        settings: &UserSettings,
    ) -> Result<Self, OpenError> {
        let absolute = std::path::absolute(path).map_err(|source| OpenError::CurrentDir {
            path: path.to_owned(),
            source,
        })?;
        // jj-lib's default workspace loader only looks in the given directory;
        // the parent search is jj-cli's `find_workspace_dir`.
        let root = absolute
            .ancestors()
            .find(|dir| dir.join(".jj").is_dir())
            .ok_or_else(|| OpenError::NotAJjRepo(path.to_owned()))?;
        let workspace = default_workspace_loader_factory().create(root)?.load(
            settings,
            &store_factories(Arc::new(NoSources)),
            &default_working_copy_factories(),
        )?;
        let repo = workspace.repo_loader().load_at_head(None).await?;
        Ok(Self { workspace, repo })
    }

    /// The directory holding `.jj`, which is the root of the working copy.
    pub fn workspace_root(&self) -> &Path {
        self.workspace.workspace_root()
    }

    /// The `.jj/repo` directory.
    pub fn repo_path(&self) -> &Path {
        self.workspace.repo_path()
    }

    /// Which object backend the repository's store uses (ADR 0128 decision 6).
    pub fn backend_kind(&self) -> BackendKind {
        backend_kind_of(self.repo.store())
    }

    /// The local object cache of a Reef-backend repository, `None` on a git backend.
    pub fn reef_cache(&self) -> Option<Arc<ObjectCache>> {
        self.repo
            .store()
            .backend_impl::<ReefBackend>()
            .map(|backend| Arc::clone(backend.cache()))
    }

    /// Clears every `on_store` flag in the Reef object cache at `reef_dir`
    /// (`.jj/repo/store/reef`), opening it offline. Restore calls it on a
    /// restored Reef repository: every object then counts as local only, so
    /// nothing is lost and nothing is evicted until a store marks it
    /// complete again (ADR 0128 decision 11).
    pub fn clear_reef_on_store(reef_dir: &Path) -> Result<(), reef_pack::CacheError> {
        ObjectCache::open(reef_dir)?.clear_on_store().map(drop)
    }

    /// The name of this workspace, `default` for the first one.
    pub fn workspace_name(&self) -> &str {
        self.workspace.workspace_name().as_str()
    }

    /// The repository as loaded, which is `Send + Sync` and may be shared
    /// with other threads (ADR 0012); it does not follow later reloads.
    pub fn readonly(&self) -> Arc<ReadonlyRepo> {
        Arc::clone(&self.repo)
    }

    /// The repository as loaded: the head this workspace snapshots
    /// against.
    pub fn head(&self) -> &Arc<ReadonlyRepo> {
        &self.repo
    }

    /// Points this workspace at `repo`, a load of the same repository at
    /// another operation, such as the head a repository thread holds. The
    /// next [`Repo::begin_snapshot`] checks the working copy against it.
    pub fn set_head(&mut self, repo: Arc<ReadonlyRepo>) {
        self.repo = repo;
    }

    /// The operation the repository is currently loaded at.
    pub fn op_id(&self) -> OperationIdHex {
        OperationIdHex::of(self.repo.op_id())
    }

    /// This workspace's working-copy commit in the loaded view.
    pub fn wc_commit(&self) -> Result<Commit, ReadError> {
        let id = self
            .repo
            .view()
            .get_wc_commit_id(self.workspace.workspace_name())
            .ok_or_else(|| ReadError::NoWorkingCopyCommit(self.workspace_name().to_owned()))?;
        Ok(self.repo.store().get_commit(id)?)
    }

    /// The number of files, symlinks, and conflicts in this workspace's
    /// working-copy commit as of the loaded view: what a full scan of its
    /// working copy walks. Reads tree objects from the store, not the disk.
    /// R1.14's `watcher.backend = "auto"` compares it with
    /// `watcher.watchman_threshold_files`.
    pub fn tracked_file_count(&self) -> Result<u64, ReadError> {
        let tree = self.wc_commit()?.tree();
        let mut count = 0;
        for (_, value) in futures::executor::block_on_stream(tree.entries()) {
            value?;
            count += 1;
        }
        Ok(count)
    }

    /// Reloads the repository at the current head operation, picking up
    /// operations written by other processes or other [`Repo`] values.
    #[tracing::instrument(skip_all, fields(repo = %self.workspace_root().display()))]
    pub async fn reload_at_head(&mut self) -> Result<(), OpenError> {
        self.repo = self
            .repo
            .reload_at_head(None)
            .await
            .map_err(OpenError::from)
            .inspect_err(|error| crate::log_failure!(error))?;
        tracing::debug!(op_id = %self.op_id(), "repository reloaded");
        Ok(())
    }

    /// [`Repo::reload_at_head`] if another process or [`Repo`] has written
    /// an operation since this one was loaded (the operation heads are no
    /// longer exactly the loaded operation); otherwise nothing, at the cost
    /// of listing the operation heads. Returns whether it reloaded.
    #[tracing::instrument(skip_all, fields(repo = %self.workspace_root().display()))]
    pub async fn reload_if_moved(&mut self) -> Result<bool, OpenError> {
        let heads = self
            .repo
            .op_heads_store()
            .get_op_heads()
            .await
            .map_err(|error| OpenError::Repo(error.into()))
            .inspect_err(|error| crate::log_failure!(error))?;
        if let [head] = heads.as_slice()
            && head == self.repo.op_id()
        {
            return Ok(false);
        }
        self.reload_at_head().await?;
        Ok(true)
    }

    /// The head commits of the loaded view, sorted by commit id.
    pub fn heads(&self) -> Result<Vec<ChangeSummary>, ReadError> {
        let wc_id = self
            .repo
            .view()
            .get_wc_commit_id(self.workspace.workspace_name());
        let mut ids: Vec<_> = self.repo.view().heads().iter().collect();
        ids.sort();
        ids.into_iter()
            .map(|id| {
                let commit = self.repo.store().get_commit(id)?;
                Ok(ChangeSummary {
                    change_id: ChangeIdHex::of(commit.change_id()),
                    commit_id: CommitIdHex::of(id),
                    description: commit.description().to_owned(),
                    is_wc: wc_id == Some(id),
                })
            })
            .collect()
    }
}

/// The working-copy commit `repo`'s view holds for `workspace` (a jj
/// workspace name), if any: what a workspace's row should name when its
/// working copy is current (R2.23).
pub fn view_wc_commit(repo: &ReadonlyRepo, workspace: &str) -> Option<CommitIdHex> {
    repo.view()
        .get_wc_commit_id(WorkspaceName::new(workspace))
        .map(CommitIdHex::of)
}

#[cfg(test)]
mod tests {
    use jj_lib::backend::ChangeId;

    use super::*;

    #[test]
    fn hex_ids_parse_lowercase_hex() {
        assert_eq!("0a1b".parse::<CommitIdHex>().unwrap().as_str(), "0a1b");
        assert!("0a1b".parse::<ChangeIdHex>().is_ok());
        assert!("".parse::<OperationIdHex>().is_err());
        assert!("abc".parse::<OperationIdHex>().is_err(), "odd length");
        assert!("0A1B".parse::<CommitIdHex>().is_err(), "uppercase");
        let error = "kzpq".parse::<ChangeIdHex>().unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidArgument);
        assert_eq!(error.to_string(), "\"kzpq\" is not a valid change id");
    }

    #[test]
    fn reverse_hex_matches_jj() {
        let id = ChangeId::try_from_hex("0123456789abcdeffedcba9876543210").unwrap();
        let hex = ChangeIdHex::of(&id);
        assert_eq!(hex.as_str(), "0123456789abcdeffedcba9876543210");
        assert_eq!(hex.reverse_hex(), id.reverse_hex());
        assert_eq!(hex.reverse_hex(), "zyxwvutsrqponmlkklmnopqrstuvwxyz");
    }
}
