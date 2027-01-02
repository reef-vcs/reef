//! Fetching from git remotes (#259, ADR 0071): `GitService.FetchGitRemote`
//! and `RebaseChange`'s first step, over `reef_lib::jj::fetch`.
//!
//! The plan and the record are repository-thread jobs under the create
//! lock shared; git's network call holds only this module's lock for the
//! (repository, remote), never the repository thread or the create lock
//! (S-182). The fetch and its record run in a task that owns that lock, so
//! a request that times out or is cancelled never leaves a fetch
//! unrecorded. Git runs under a guard (`crate::git`) that ends it at
//! `[fetch] timeout` (R4.14); a dropped connection is tried once more. A
//! fetch that finds an unrecorded push's commit records the push first, so
//! the commit is not imported as someone else's. Where no git program is
//! found, Reef's own git code runs in git's place, under the same guard.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::FutureExt as _;
use reef_api::v1;
use reef_lib::error::{Classify, ErrorChain, ErrorKind};
use reef_lib::jj::fetch::{self, FetchError, FetchPlan, FetchedRefs, RecordedFetch};
use reef_lib::jj::outcome::RemoteBranch;
use reef_lib::jj::push::{self, GitFailure, PushError};
use reef_lib::jj::{OpKind, OpMeta, out_of_pack_slots};
use tokio::sync::OwnedMutexGuard;
use tokio::time::Instant;

use crate::daemon::AppState;
use crate::error::{Advice, Advise};
use crate::git::{Excess, Guards, Stopped};
use crate::model::{RepoId, WorkspaceRecord};
use crate::repo::{RepoHandle, RepoThreadError};
use crate::workspace::ManagerError;

/// Why a fetch failed, beyond reef-lib's [`FetchError`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum FetchFailure {
    /// Planning, fetching or recording failed.
    #[error(transparent)]
    Fetch(#[from] FetchError),
    /// `[fetch] enabled` is false.
    #[error("fetching is disabled by the daemon's [fetch] enabled")]
    Disabled {
        /// The daemon's config file.
        config: PathBuf,
    },
    /// The caller came through the remote listener.
    #[error("fetching is refused through the remote listener")]
    RemoteDenied,
    /// The fetch did not finish in time.
    #[error("the fetch did not finish within {}", crate::config::format_duration(*.0))]
    Timeout(Duration),
    /// Another fetch from the remote is still running.
    #[error("another fetch from {0} is still running")]
    InProgress(String),
    /// Git passed a bound and was ended.
    #[error("{0} and was ended")]
    MemoryLimit(Excess),
    /// The guard git runs under did not run.
    #[error("cannot run git under its guard, {}", .0.display())]
    GuardUnavailable(PathBuf),
    /// The repository thread failed.
    #[error(transparent)]
    Thread(#[from] RepoThreadError),
    /// The manager failed.
    #[error(transparent)]
    Manager(#[from] ManagerError),
    /// The fetch's thread panicked.
    #[error("the fetch panicked")]
    Panicked,
}

impl From<PushError> for FetchFailure {
    fn from(error: PushError) -> Self {
        FetchFailure::Fetch(FetchError::Plan(error))
    }
}

impl Classify for FetchFailure {
    fn kind(&self) -> ErrorKind {
        match self {
            FetchFailure::Fetch(error) => error.kind(),
            FetchFailure::Disabled { .. } | FetchFailure::RemoteDenied => {
                ErrorKind::PermissionDenied
            }
            FetchFailure::Timeout(_)
            | FetchFailure::InProgress(_)
            | FetchFailure::MemoryLimit(_)
            | FetchFailure::GuardUnavailable(_) => ErrorKind::Unavailable,
            FetchFailure::Thread(error) => error.kind(),
            FetchFailure::Manager(error) => error.kind(),
            FetchFailure::Panicked => ErrorKind::Internal,
        }
    }
}

impl FetchFailure {
    /// Its reason and metadata, as `crate::error` reports them; `None` for
    /// a failure the source chain names.
    pub(crate) fn reason(&self) -> Option<(&'static str, Vec<(&'static str, String)>)> {
        use reef_api::error as reason;
        Some(match self {
            FetchFailure::Disabled { .. } => (reason::FETCH_DISABLED, Vec::new()),
            FetchFailure::RemoteDenied => (reason::REMOTE_FETCH_DENIED, Vec::new()),
            FetchFailure::Timeout(_) => (reason::FETCH_TIMEOUT, Vec::new()),
            FetchFailure::InProgress(remote) => (
                reason::FETCH_IN_PROGRESS,
                vec![("git_remote", remote.clone())],
            ),
            FetchFailure::MemoryLimit(excess) => {
                (reason::GIT_MEMORY_LIMIT, vec![excess.metadata()])
            }
            FetchFailure::GuardUnavailable(program) => (
                reason::GIT_GUARD_UNAVAILABLE,
                vec![("program", program.display().to_string())],
            ),
            FetchFailure::Fetch(error) => return fetch_reason(error),
            _ => return None,
        })
    }
}

fn fetch_reason(error: &FetchError) -> Option<(&'static str, Vec<(&'static str, String)>)> {
    use reef_api::error as reason;
    Some(match error {
        FetchError::Plan(PushError::NoGitBackend) => (reason::NO_GIT_BACKEND, Vec::new()),
        FetchError::Plan(PushError::RemoteRequired { remotes }) => (
            reason::GIT_REMOTE_REQUIRED,
            vec![("remotes", remotes.join(","))],
        ),
        FetchError::Plan(PushError::InvalidRemote(name)) => (
            reason::INVALID_GIT_REMOTE,
            vec![("git_remote", name.clone())],
        ),
        FetchError::Plan(PushError::RemoteNotFound { remote, remotes }) => (
            reason::GIT_REMOTE_NOT_FOUND,
            vec![
                ("git_remote", remote.clone()),
                ("remotes", remotes.join(",")),
            ],
        ),
        FetchError::Plan(PushError::InvalidBranch(branch)) => {
            (reason::INVALID_BRANCH, vec![("branch", branch.clone())])
        }
        FetchError::TooManyBranches => (reason::INVALID_BRANCH, Vec::new()),
        FetchError::NoBranch { remote } => {
            (reason::INVALID_BRANCH, vec![("git_remote", remote.clone())])
        }
        FetchError::Git { failure, stderr } => (
            match failure {
                GitFailure::Auth => reason::GIT_AUTH_FAILED,
                GitFailure::Unreachable => reason::GIT_UNREACHABLE,
                GitFailure::Dropped | GitFailure::Other => reason::GIT_FETCH_FAILED,
            },
            vec![("git_stderr", stderr.clone())],
        ),
        FetchError::Rejected(refs) => {
            (reason::GIT_FETCH_FAILED, vec![("git_stderr", refs.clone())])
        }
        FetchError::GitNotFound(path) => (reason::GIT_NOT_FOUND, vec![("git", path.clone())]),
        FetchError::GitTooOld(_) => (reason::GIT_TOO_OLD, Vec::new()),
        FetchError::Setting(name) => (
            reason::GIT_SETTING_UNSUPPORTED,
            vec![("setting", name.clone())],
        ),
        FetchError::Required(what) => (
            reason::GIT_REQUIRED,
            vec![("needs", what.as_str().to_owned())],
        ),
        FetchError::SshNotFound(program) => (reason::SSH_NOT_FOUND, vec![("ssh", program.clone())]),
        FetchError::Damaged { stderr, .. } => (
            reason::GIT_FETCH_FAILED,
            vec![("git_stderr", stderr.clone())],
        ),
        _ => return None,
    })
}

impl Advise for FetchFailure {
    fn advice(&self) -> Option<Advice> {
        match self {
            FetchFailure::Disabled { config } => Some(Advice::hint(format!(
                "The daemon's [fetch] enabled is false in {}; `reef rebase --no-fetch` rebases onto the trunk Reef last saw.",
                config.display()
            ))),
            FetchFailure::RemoteDenied => Some(Advice::hint(
                "Fetch from the daemon's machine: a remote token never reaches the user's git credentials.",
            )),
            FetchFailure::Timeout(after) => Some(Advice::hint(format!(
                "Git did not finish within {}. Fetch again, or raise [fetch] timeout.",
                crate::config::format_duration(*after)
            ))),
            FetchFailure::MemoryLimit(Excess::Held(_)) => Some(Advice::hint(
                "Git and what it started passed [git] memory_limit. A large or damaged repository does this; raise the limit in the daemon's config file if this fetch needs more.",
            )),
            FetchFailure::MemoryLimit(Excess::Wrote) => Some(Advice::hint(
                "Git wrote more than any healthy fetch does: the remote sends without end.",
            )),
            FetchFailure::GuardUnavailable(_) => Some(Advice::hint(
                "Git runs under `reef`, which the daemon did not find or cannot run, or which cannot write under the state directory; after an upgrade or a moved install, restart the daemon (`reef daemon stop`).",
            )),
            FetchFailure::InProgress(_) => Some(Advice::hint(
                "An earlier fetch from this remote is still running; fetch again when it ends.",
            )),
            FetchFailure::Fetch(error) => fetch_advice(error),
            _ => None,
        }
    }
}

fn fetch_advice(error: &FetchError) -> Option<Advice> {
    match error {
        FetchError::Plan(PushError::NoGitBackend) => Some(Advice::hint(
            "The repository has no git backend, so there is nothing to fetch from; rebase with `--no-fetch`.",
        )),
        FetchError::Plan(PushError::RemoteRequired { remotes }) => {
            Some(Advice::hint(if remotes.is_empty() {
                "The repository has no git remote; add one with `git remote add origin <url>`, or rebase with `--no-fetch`.".to_owned()
            } else {
                format!(
                    "Several remotes and none is `origin` ({}): fetch one with `reef fetch --git-remote <name>`, or rebase onto `<branch>@<name>` with `--onto`.",
                    remotes.join(", ")
                )
            }))
        }
        FetchError::Plan(PushError::RemoteNotFound { remotes, .. }) => Some(Advice::hint(format!(
            "The repository's git remotes are: {}.",
            if remotes.is_empty() {
                "none".to_owned()
            } else {
                remotes.join(", ")
            }
        ))),
        FetchError::NoBranch { .. } => Some(Advice::hint(
            "Name the branch with `--branch`, or create a `main` bookmark for trunk().",
        )),
        FetchError::Git {
            failure: GitFailure::Auth,
            ..
        } => Some(Advice::hint(
            "Git could not authenticate as the daemon: it runs with the daemon's environment and never prompts. Check that `git fetch` works from a terminal, that the daemon's environment has your SSH agent (SSH_AUTH_SOCK) or a credential helper, then restart the daemon; or rebase with `--no-fetch`.",
        )),
        FetchError::Git {
            failure: GitFailure::Unreachable,
            ..
        } => Some(Advice::hint(
            "The remote could not be reached. Rebase onto the trunk Reef last saw with `--no-fetch`, or retry when online.",
        )),
        FetchError::GitNotFound(_) => Some(Advice::hint(
            "Install git, or point jj's `git.executable-path` at it.",
        )),
        FetchError::GitTooOld(_) => Some(Advice::hint(
            "Upgrade git: jj-lib's fetch needs a newer one.",
        )),
        FetchError::Setting(name) => Some(Advice::hint(format!(
            "No git program was found, and Reef's own git code cannot follow {name}. Install git, or remove the setting from git's configuration or the daemon's environment."
        ))),
        FetchError::Required(_) => Some(Advice::hint(
            "Install git: the daemon uses it as soon as it is on its PATH.",
        )),
        FetchError::SshNotFound(_) => Some(Advice::hint(
            "Install OpenSSH, or name your ssh program in git's core.sshCommand.",
        )),
        FetchError::Damaged {
            git_dir, remote, ..
        } => Some(Advice::hint(mend(git_dir, remote))),
        _ => None,
    }
}

/// How to mend a repository that lost objects, as a power cut can leave it
/// (docs/rebasing.md, "A repository that lost objects"). The commands are run
/// as written by `fetch_without_git::the_hint_mends_a_repository_that_lost_objects`.
fn mend(git_dir: &std::path::Path, remote: &str) -> String {
    // In single quotes, as a shell reads it back.
    let git_dir = git_dir.display().to_string().replace('\'', "'\\''");
    format!(
        "Something this repository held is gone, as after a power cut. With git installed, run `find '{git_dir}/objects' -type f \\( -size 0 -o -name multi-pack-index \\) -delete`, then `git --git-dir '{git_dir}' fetch --refetch {remote}`. If git answers `bad object <ref>`, the remote no longer has what that ref names: remove it with `git --git-dir '{git_dir}' update-ref -d '<ref>'` and fetch again. What only this repository had cannot be brought back."
    )
}

type LockKey = (RepoId, String);

/// The fetch locks of the process: per (repository, remote).
fn locks() -> &'static Mutex<HashMap<LockKey, Arc<tokio::sync::Mutex<()>>>> {
    static LOCKS: std::sync::OnceLock<Mutex<HashMap<LockKey, Arc<tokio::sync::Mutex<()>>>>> =
        std::sync::OnceLock::new();
    LOCKS.get_or_init(Mutex::default)
}

fn lock_for(key: LockKey) -> Arc<tokio::sync::Mutex<()>> {
    let mut locks = locks()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    locks.retain(|_, lock| Arc::strong_count(lock) > 1);
    Arc::clone(locks.entry(key).or_default())
}

/// What [`fetch()`] needs.
#[derive(Clone, Debug)]
pub struct FetchInput {
    /// The repository.
    pub repo: RepoId,
    /// Its thread.
    pub handle: RepoHandle,
    /// The workspace the request names.
    pub workspace: Option<WorkspaceRecord>,
    /// Who asked.
    pub agent: Option<String>,
    /// The remote; empty to choose.
    pub remote: String,
    /// The branches; empty for trunk's.
    pub branches: Vec<String>,
    /// Local bookmarks to follow fast forward only, besides the
    /// repository's pushing destinations, which every fetch follows
    /// (R3.17): a batch's own destination before its first push.
    pub follow: Vec<String>,
    /// A wait shorter than `[fetch] timeout` (a batch's fetch, R3.17).
    pub timeout: Option<Duration>,
}

/// Plans, fetches and records `input`'s fetch. Refused when `[fetch]
/// enabled` is false.
pub async fn fetch(
    state: &Arc<AppState>,
    input: FetchInput,
) -> Result<RecordedFetch, FetchFailure> {
    if !state.config.file.fetch.enabled {
        return Err(FetchFailure::Disabled {
            config: state.config.paths.config_file.clone(),
        });
    }
    let longest = state.config.file.fetch.timeout;
    let timeout = input.timeout.map_or(longest, |wait| wait.min(longest));
    let started = Instant::now();
    let wait = started + timeout;
    let (plan, readonly) = plan_job(state, &input).await?;
    let lock = lock_for((input.repo, plan.remote.clone()));
    let Ok(guard) = tokio::time::timeout_at(wait, lock.lock_owned()).await else {
        return Err(FetchFailure::InProgress(plan.remote));
    };
    // A batch's shorter wait ends the request, not git, which has the whole
    // of [fetch] timeout.
    let work = fetch_and_record(state, &input, plan, readonly, guard, started + longest);
    match tokio::time::timeout_at(wait, work).await {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => Err(FetchFailure::Panicked),
        Err(_) => Err(FetchFailure::Timeout(timeout)),
    }
}

/// What the fetch's step brought.
enum Step {
    /// git moved jj's fetched refs itself.
    Moved(FetchedRefs),
    /// Reef's own git code moved none: [`move_refs`] does.
    Taken(Box<fetch::Taken>),
}

/// Fetches and records in a task that holds the remote's lock until it
/// ends.
fn fetch_and_record(
    state: &Arc<AppState>,
    input: &FetchInput,
    plan: FetchPlan,
    readonly: Arc<reef_lib::jj::ReadonlyRepo>,
    guard: OwnedMutexGuard<()>,
    deadline: Instant,
) -> tokio::task::JoinHandle<Result<RecordedFetch, FetchFailure>> {
    let state = Arc::clone(state);
    let input = input.clone();
    tokio::spawn(async move {
        let _guard = guard;
        // Held until the refs name what was fetched, which a shutdown waits
        // for.
        let moving = Arc::clone(&state.moving).read_owned().await;
        let fetching = {
            let state = Arc::clone(&state);
            tokio::task::spawn_blocking(move || fetch_guarded(&state, &readonly, &plan, deadline))
        };
        let fetched = match fetching.await.map_err(|_| FetchFailure::Panicked)?? {
            Step::Moved(fetched) => fetched,
            Step::Taken(taken) => {
                if let Some(wait) = reef_lib::git_wire::asked("answered") {
                    tokio::time::sleep(wait).await;
                }
                move_refs(&state, &input, *taken).await?
            }
        };
        drop(moving);
        record(&state, &input, &fetched).await
    })
}

/// The fetch under its guard, once more after a dropped connection. Blocks
/// on git.
fn fetch_guarded(
    state: &AppState,
    readonly: &Arc<reef_lib::jj::ReadonlyRepo>,
    plan: &FetchPlan,
    deadline: Instant,
) -> Result<Step, FetchFailure> {
    let mut tried = false;
    // Chosen once, before anything connects.
    let own = Guards::uses_own_git(&state.config);
    loop {
        let (step, fetched) = if own {
            let step = state.git.own_step(&state.config, deadline);
            let (command, response) = (step.command(), step.response());
            let env = &crate::publish::env;
            let fetched = fetch::fetch_own(readonly, plan, env, command, &response);
            (step, fetched.map(|taken| Step::Taken(Box::new(taken))))
        } else {
            let step = state.git.step(&state.config, deadline);
            let fetched = fetch::fetch(readonly, plan, &crate::publish::env, &step.runner);
            (step, fetched.map(Step::Moved))
        };
        let error = match fetched {
            Ok(fetched) => return Ok(fetched),
            Err(error) => error,
        };
        if matches!(
            error,
            FetchError::Git { .. } | FetchError::GitNotFound(_) | FetchError::GitTooOld(_)
        ) && let Some(stopped) = step.stopped()
        {
            return Err(match stopped {
                Stopped::Deadline => FetchFailure::Timeout(state.config.file.fetch.timeout),
                Stopped::Over(excess) => FetchFailure::MemoryLimit(excess),
                Stopped::NoGuard(program) => FetchFailure::GuardUnavailable(program),
                Stopped::NoGit(git) => FetchError::GitNotFound(git).into(),
            });
        }
        let dropped = matches!(
            error,
            FetchError::Git {
                failure: GitFailure::Dropped,
                ..
            }
        );
        if tried || !dropped || Instant::now() >= deadline {
            return Err(error.into());
        }
        tried = true;
        tracing::info!(git_remote = %plan.remote, "the connection dropped; fetching once more");
    }
}

/// Moves jj's fetched refs to what Reef's own git code fetched, on the
/// repository's thread, as the daemon's other ref edits are made. No timeout
/// or cancel ends it: a lock of git's left behind would stop the repository.
async fn move_refs(
    state: &AppState,
    input: &FetchInput,
    taken: fetch::Taken,
) -> Result<FetchedRefs, FetchFailure> {
    let create_lock = state.manager.repo_lock(input.repo);
    let _shared = create_lock.read().await;
    input
        .handle
        .call_async(move |head| {
            async move { Ok::<_, FetchFailure>(taken.move_refs(&head.repo.readonly())?) }
                .boxed_local()
        })
        .await?
}

/// The plan job on the repository thread, under the create lock shared:
/// imports git refs, reads the git configuration as it is now, then plans.
async fn plan_job(
    state: &AppState,
    input: &FetchInput,
) -> Result<(FetchPlan, Arc<reef_lib::jj::ReadonlyRepo>), FetchFailure> {
    let create_lock = state.manager.repo_lock(input.repo);
    let _shared = create_lock.read().await;
    let workspace = input.workspace.as_ref().map(|record| record.id);
    let agent = input
        .agent
        .clone()
        .or_else(|| input.workspace.as_ref().map(|record| record.owner.clone()));
    let (remote, branches) = (input.remote.clone(), input.branches.clone());
    input
        .handle
        .call_async(move |head| {
            async move {
                crate::workspace::refresh_for_resolve(
                    head,
                    &crate::workspace::import_meta(workspace, agent.as_deref()),
                )
                .await
                .map_err(FetchFailure::from)?;
                let repo =
                    push::with_current_git_config(&head.repo.readonly(), head.repo.repo_path())
                        .await?;
                let plan = fetch::plan_fetch(&repo, &remote, &branches)?;
                Ok::<_, FetchFailure>((plan, repo))
            }
            .boxed_local()
        })
        .await?
}

/// The record job on the repository thread, under the create lock shared.
async fn record(
    state: &AppState,
    input: &FetchInput,
    fetched: &FetchedRefs,
) -> Result<RecordedFetch, FetchFailure> {
    let mut meta = OpMeta::new(OpKind::Fetch, fetch::fetch_description(fetched));
    meta.workspace = input.workspace.as_ref().map(|record| record.id.as_hex());
    meta.agent = input
        .agent
        .clone()
        .or_else(|| input.workspace.as_ref().map(|record| record.owner.clone()));
    // A pushing destination is only ever fast-forwarded by a fetch, never
    // merged into a conflict that would stop its landings (R3.17).
    let mut follow = input.follow.clone();
    match state.db.destination_pushes(Some(input.repo)) {
        // Only the destinations that push to the remote fetched from: a
        // fetch of another remote never moves them.
        Ok(rows) => follow.extend(
            rows.into_iter()
                .filter(|row| row.git_remote == fetched.remote)
                .map(|row| row.destination),
        ),
        Err(error) => {
            tracing::warn!(error = %ErrorChain(&error), "cannot read the pushing destinations; following only the request's");
        }
    }
    follow.sort();
    follow.dedup();
    // First, so the commit of an unrecorded push is known as pushed and not
    // imported as a new head, which would make its change divergent.
    let target = crate::publish::PushTarget {
        repo: input.repo,
        handle: input.handle.clone(),
        meta: OpMeta {
            kind: OpKind::Publish,
            description: String::new(),
            ..meta.clone()
        },
        timeout: state.config.file.publish.timeout,
    };
    for one in &fetched.refs {
        let held = RemoteBranch(vec![one.commit.clone()]);
        let branch = (fetched.remote.as_str(), one.branch.as_str());
        if let Err(error) = crate::publish::record_fetched(state, &target, branch, &held).await {
            tracing::warn!(error = %ErrorChain(&error), branch = %one.branch, "cannot record an earlier push");
        }
    }
    let create_lock = state.manager.repo_lock(input.repo);
    let _shared = create_lock.read().await;
    let fetched = fetched.clone();
    let recorded = input
        .handle
        .call_async(move |head| {
            async move {
                head.refresh().await.map_err(ManagerError::from)?;
                // Other fetches add packs while this runs, and a store has
                // room for only a few more than it opened with. A run that
                // cannot read them records nothing, so it is made again on a
                // new store.
                let mut again = 4;
                loop {
                    match head
                        .repo
                        .record_fetch_following(&fetched, &follow, &meta)
                        .await
                    {
                        Err(error) if again > 0 && out_of_pack_slots(&error) => {
                            again -= 1;
                            head.note_packs_outgrown();
                            head.reload().await.map_err(ManagerError::from)?;
                        }
                        recorded => return Ok::<_, FetchFailure>(recorded?),
                    }
                }
            }
            .boxed_local()
        })
        .await??;
    tracing::info!(
        git_remote = %recorded.remote,
        branches_count = recorded.branches.len(),
        op_id = recorded.op_id.as_ref().map(ToString::to_string).unwrap_or_default(),
        "fetched"
    );
    Ok(recorded)
}

/// `recorded` as the API reports it.
pub fn message(recorded: &RecordedFetch) -> v1::Fetched {
    let mut notes = Vec::new();
    let branches = recorded
        .branches
        .iter()
        .map(|branch| {
            if branch.missing {
                notes.push(format!(
                    "{} has no branch {}; nothing was changed for it",
                    recorded.remote, branch.branch
                ));
            }
            match branch.left {
                Some(fetch::Left::Diverged) => notes.push(format!(
                    "{} pushes landed history to {}, so it is only fast-forwarded: it and {}@{} have diverged, and it was left as it is (`reef landing pushes`)",
                    branch.branch, recorded.remote, branch.branch, recorded.remote
                )),
                Some(fetch::Left::Policy) => notes.push(format!(
                    "{}@{} changes reef-policy.toml or reef-checks.toml, so {} was not fast-forwarded to it (`reef landing pushes`)",
                    branch.branch, recorded.remote, branch.branch
                )),
                None => {}
            }
            if branch.checked_out_left {
                notes.push(format!(
                    "the local bookmark {} is git's checked-out branch, so it was left as it is; {}@{} moved",
                    branch.branch, branch.branch, recorded.remote
                ));
            }
            v1::FetchedBranch {
                branch: branch.branch.clone(),
                commit_id: branch
                    .commit
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_default(),
                previous_commit_id: branch
                    .previous
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_default(),
                local_moved: branch.local_moved,
                missing: branch.missing,
            }
        })
        .collect();
    v1::Fetched {
        git_remote: recorded.remote.clone(),
        branches,
        notes,
    }
}
