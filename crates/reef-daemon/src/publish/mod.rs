//! Publishing a change to a git remote (#258, ADR 0070,
//! `docs/publishing.md`).
//!
//! [`publish`] runs reef-lib's three steps (`reef_lib::jj::push`): the
//! plan on the repository thread under the create lock shared, the push
//! off the repository thread with only the branch's publish lock held, and
//! the record on the repository thread under the create lock shared; then
//! R1.16's flag is cleared on the snapshots the push sent. The create lock
//! is never held across the push, so a slow remote holds back neither GC
//! nor another agent's writes, and the repository thread never waits on the
//! network.
//!
//! **The branch lock.** One `tokio` mutex per (repository, remote, branch),
//! held from the plan to the record, so two publishes of one branch run
//! one after the other.
//!
//! **What happened** (R4.14). Git runs under a guard (`crate::git`) that
//! ends it at `[publish] timeout`. A push ends done, not done or unknown
//! (`reef_lib::jj::outcome`). It is written down before git runs: a later
//! push or fetch that finds its commit on the remote records it
//! (`record_attempts`). A refusal can answer a copy of the push sent a
//! second time, so the branch is read once after it (`check_refusal`).

pub mod hosts;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use futures::FutureExt as _;
use reef_api::v1;
use reef_lib::error::{Classify, ErrorChain, ErrorKind};
use reef_lib::jj::log::{ChangeInfo, Describer};
use reef_lib::jj::outcome::{self, PushOutcome, PushTargets, RemoteBranch, Seen, UnknownPush};
use reef_lib::jj::push::{
    self, GitFailure, PushError, PushMode, PushPlan, PushRequest, PushUpdate, Pushed, RecordedPush,
    Unpublishable,
};
use reef_lib::jj::revset::RevsetScope;
use reef_lib::jj::{OpKind, OpMeta};
use tokio::sync::OwnedMutexGuard;
use tokio::time::Instant;

use crate::daemon::AppState;
use crate::db::PushAttempt;
use crate::error::Advice;
use crate::git::{Excess, Stopped};
use crate::model::{RepoId, Timestamp, WorkspaceRecord};
use crate::repo::{RepoHandle, RepoThreadError};
use crate::snapshot::index;
use crate::workspace::ManagerError;

/// Why a publish failed, beyond reef-lib's [`PushError`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PublishError {
    /// Planning, pushing or recording failed.
    #[error(transparent)]
    Push(#[from] PushError),
    /// `[publish] enabled` is false.
    #[error("publishing is disabled by the daemon's [publish] enabled")]
    Disabled,
    /// The caller came through the remote listener.
    #[error("publishing is refused through the remote listener")]
    RemoteDenied,
    /// The daemon's `[identity]` is the default.
    #[error("the daemon's identity is the default reef <{email}>")]
    IdentityUnset {
        /// The default email.
        email: String,
    },
    /// The push did not finish in time.
    #[error("the push did not finish within {}", crate::config::format_duration(*after))]
    Timeout {
        /// `[publish] timeout`.
        after: Duration,
        /// What is known of the push; `None` when nothing was sent.
        push: Option<Box<UnknownPush>>,
    },
    /// Another publish of the branch is still pushing.
    #[error("another publish of {remote}/{branch} is still pushing")]
    InProgress {
        /// The remote.
        remote: String,
        /// The branch.
        branch: String,
    },
    /// Git passed a bound and was ended.
    #[error("{excess} and was ended")]
    MemoryLimit {
        /// The bound.
        excess: Excess,
        /// What is known of the push; `None` when nothing was sent.
        push: Option<Box<UnknownPush>>,
    },
    /// The guard git runs under did not run.
    #[error("cannot run git under its guard, {}", .0.display())]
    GuardUnavailable(PathBuf),
    /// The remote, or git's lease, refused the push, and the branch could not
    /// be read: a copy of the push sent before may have applied it. It stays
    /// written down.
    #[error("{cause}")]
    Unchecked {
        /// The refusal.
        cause: PushError,
        /// The sentence a hint adds: what could not be checked.
        note: Box<str>,
    },
    /// The remote took the push, and writing that down failed. The push
    /// stays in `push_attempts`, and a later push or fetch records it.
    #[error("{remote}/{branch} took the push, and recording it failed")]
    Unrecorded {
        /// The remote.
        remote: String,
        /// The branch.
        branch: String,
        /// Why.
        #[source]
        cause: Box<PublishError>,
    },
    /// The repository thread failed.
    #[error(transparent)]
    Thread(#[from] RepoThreadError),
    /// The manager failed.
    #[error(transparent)]
    Manager(#[from] ManagerError),
    /// The database failed.
    #[error(transparent)]
    Db(#[from] crate::db::DbError),
    /// The push's thread panicked.
    #[error("the push panicked")]
    Panicked,
}

impl Classify for PublishError {
    fn kind(&self) -> ErrorKind {
        match self {
            PublishError::Push(error) | PublishError::Unchecked { cause: error, .. } => {
                error.kind()
            }
            PublishError::Disabled | PublishError::RemoteDenied => ErrorKind::PermissionDenied,
            PublishError::IdentityUnset { .. } => ErrorKind::Conflict,
            PublishError::Timeout { .. }
            | PublishError::InProgress { .. }
            | PublishError::MemoryLimit { .. }
            | PublishError::GuardUnavailable(_) => ErrorKind::Unavailable,
            PublishError::Unrecorded { cause, .. } => cause.kind(),
            PublishError::Thread(error) => error.kind(),
            PublishError::Manager(error) => error.kind(),
            PublishError::Db(error) => error.kind(),
            PublishError::Panicked => ErrorKind::Internal,
        }
    }
}

impl PublishError {
    /// reef-lib's error, also of a refusal that could not be checked.
    pub(crate) fn push_error(&self) -> Option<&PushError> {
        match self {
            PublishError::Push(error) | PublishError::Unchecked { cause: error, .. } => Some(error),
            _ => None,
        }
    }

    /// What a hint adds when the branch could not be checked, else nothing.
    pub(crate) fn unchecked_note(&self) -> &str {
        match self {
            PublishError::Unchecked { note, .. } => note,
            _ => "",
        }
    }
}

/// What a request's errors need to read well: where the daemon runs and
/// what it was asked.
#[derive(Clone, Debug, Default)]
pub struct Context {
    /// The daemon's pid.
    pub pid: u32,
    /// Whether the daemon's environment has `SSH_AUTH_SOCK`.
    pub ssh_auth_sock: bool,
    /// The repository's root.
    pub root: PathBuf,
    /// The revision the request named.
    pub revision: String,
    /// The daemon's config file.
    pub config_path: PathBuf,
    /// The configured remotes, when known.
    pub remotes: Vec<String>,
    /// Whether this is a landing push, which the landing worker tries again.
    pub landing: bool,
}

impl Context {
    /// The context of a request in `state` naming `revision` in `root`.
    pub fn new(state: &AppState, root: PathBuf, revision: &str) -> Context {
        Context {
            pid: std::process::id(),
            ssh_auth_sock: std::env::var_os("SSH_AUTH_SOCK").is_some_and(|value| !value.is_empty()),
            root,
            revision: revision.to_owned(),
            config_path: state.config.paths.config_file.clone(),
            remotes: Vec::new(),
            landing: false,
        }
    }

    /// The context of a landing push, which the landing worker tries again.
    pub(crate) fn of_landing(mut self) -> Context {
        self.landing = true;
        self
    }
}

/// `error` as a status with its reason, metadata, hint and `next`.
pub fn status(error: &PublishError, context: &Context) -> tonic::Status {
    let kind = error.kind();
    let Some((reason, metadata, advice)) = describe(error, context) else {
        return crate::error::status_from(error, kind);
    };
    let message = ErrorChain(error).to_string();
    if !kind.is_caller_error() {
        tracing::error!(error = %message, ?kind, "publish failed");
    }
    let detail = v1::ErrorDetail {
        kind: crate::error::proto_kind(kind).into(),
        reason: reason.to_owned(),
        chain: crate::error::chain(error),
        hint: advice.hint,
        next: advice.next,
        metadata,
    };
    reef_api::error::status(crate::error::code_of(kind), message, &detail)
}

type Described = (&'static str, BTreeMap<String, String>, Advice);

/// The reason constant and advice of `error`, as a landing push's row keeps
/// them (R3.17); `None` for an error the daemon's general mapping reads.
pub(crate) fn reason_and_advice(
    error: &PublishError,
    context: &Context,
) -> Option<(&'static str, Advice)> {
    describe(error, context).map(|(reason, _, advice)| (reason, advice))
}

fn meta(pairs: &[(&str, String)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect()
}

fn argv(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| (*word).to_owned()).collect()
}

/// The reason, metadata and advice of a publish error; `None` for one the
/// daemon's general mapping reads (revisions, rewrites, the store).
fn describe(error: &PublishError, context: &Context) -> Option<Described> {
    use reef_api::error as reason;
    let hint = |text: String| Advice {
        hint: text,
        next: Vec::new(),
    };
    Some(match error {
        PublishError::Disabled => (
            reason::PUBLISH_DISABLED,
            BTreeMap::new(),
            hint(format!(
                "The daemon's [publish] enabled is false in {}; set it to true and restart the daemon to publish.",
                context.config_path.display()
            )),
        ),
        PublishError::RemoteDenied => (
            reason::REMOTE_PUBLISH_DENIED,
            BTreeMap::new(),
            hint("Publish from the daemon's machine: a remote token never reaches the user's git credentials.".to_owned()),
        ),
        PublishError::IdentityUnset { email } => (
            reason::IDENTITY_UNSET,
            BTreeMap::new(),
            hint(format!(
                "Publishing and sign-offs use the daemon's identity, which is the default reef <{email}>. Set [identity] name and email in {}, then restart the daemon (`reef daemon stop`; the next reef command starts it).",
                context.config_path.display()
            )),
        ),
        PublishError::Timeout { after, push } => {
            let why = format!(
                "Git was ended after {}.",
                crate::config::format_duration(*after)
            );
            (
                reason::PUBLISH_TIMEOUT,
                push.as_deref().map(unknown_metadata).unwrap_or_default(),
                unsettled(
                    &why,
                    push.as_deref(),
                    context,
                    "Raise [publish] timeout if the push needs longer.",
                ),
            )
        }
        PublishError::MemoryLimit { excess, push } => {
            let (why, then) = match excess {
                Excess::Held(_) => (
                    "Git and what it started passed [git] memory_limit and were ended.",
                    format!(
                        "A large push may need more: raise the limit in {}, or make git hold less with its own `git config pack.windowMemory` (such as 1g).",
                        context.config_path.display()
                    ),
                ),
                Excess::Wrote => (
                    "Git wrote more than any healthy push does and was ended: the remote, or a hook on it, sends without end.",
                    String::new(),
                ),
            };
            let mut metadata = push.as_deref().map(unknown_metadata).unwrap_or_default();
            metadata.extend([excess.metadata()].map(|(key, value)| (key.to_owned(), value)));
            (
                reason::GIT_MEMORY_LIMIT,
                metadata,
                unsettled(why, push.as_deref(), context, &then),
            )
        }
        PublishError::GuardUnavailable(program) => (
            reason::GIT_GUARD_UNAVAILABLE,
            meta(&[("program", program.display().to_string())]),
            Advice {
                hint: "Git runs under `reef`, which the daemon did not find or cannot run, or which cannot write under the state directory; after an upgrade or a moved install, restart the daemon. The next reef command starts it.".to_owned(),
                next: argv(&["reef", "daemon", "stop"]),
            },
        ),
        PublishError::InProgress { remote, branch } => (
            reason::PUBLISH_IN_PROGRESS,
            meta(&[("git_remote", remote.clone()), ("branch", branch.clone())]),
            hint("An earlier publish of this branch is still pushing; publish again when it ends.".to_owned()),
        ),
        PublishError::Unrecorded { remote, branch, .. } => {
            describe_unrecorded(remote, branch, context)
        }
        PublishError::Push(cause) | PublishError::Unchecked { cause, .. } => {
            let (reason, metadata, mut advice) = describe_push(cause, context)?;
            advice.hint.push_str(error.unchecked_note());
            return Some((reason, metadata, advice));
        }
        _ => return None,
    })
}

/// A publish the remote took and Reef could not record.
fn describe_unrecorded(remote: &str, branch: &str, context: &Context) -> Described {
    (
        reef_api::error::PUSH_OUTCOME_UNKNOWN,
        meta(&[
            ("git_remote", remote.to_owned()),
            ("branch", branch.to_owned()),
        ]),
        Advice {
            hint: format!(
                "{remote}/{branch} took the push, but Reef could not record it; publishing again records it."
            ),
            next: argv(&[
                "reef",
                "publish",
                context.revision.trim(),
                "--git-remote",
                remote,
                "--branch",
                branch,
            ]),
        },
    )
}

#[expect(
    clippy::too_many_lines,
    reason = "one arm per reason, each with its hint"
)]
fn describe_push(error: &PushError, context: &Context) -> Option<Described> {
    use reef_api::error as reason;
    let hint = |text: String| Advice {
        hint: text,
        next: Vec::new(),
    };
    let with = |text: String, next: Vec<String>| Advice { hint: text, next };
    let commit = |offending: &push::Offending| {
        meta(&[
            ("change_id", offending.change.to_string()),
            ("commit_id", offending.commit.to_string()),
        ])
    };
    let short = |change: &reef_lib::jj::ChangeIdHex| {
        change.reverse_hex().chars().take(12).collect::<String>()
    };
    Some(match error {
        PushError::Empty(offending) => {
            let next = if context.revision.trim() == "@" {
                argv(&["reef", "publish", "@-"])
            } else {
                Vec::new()
            };
            (
                reason::CHANGE_EMPTY,
                meta(&[("change_id", offending.change.to_string())]),
                with(
                    "The change changes nothing. Edit files first, or publish its parent.".to_owned(),
                    next,
                ),
            )
        }
        PushError::Undescribed(offending) => (
            reason::CHANGE_UNDESCRIBED,
            commit(offending),
            hint(if offending.is_target {
                format!(
                    "A published commit needs a description: `reef publish {} -m \"<summary>\"`.",
                    context.revision.trim()
                )
            } else {
                format!(
                    "An ancestor the remote lacks has no description: `reef describe {} -m \"<summary>\"`, then publish again.",
                    short(&offending.change)
                )
            }),
        ),
        PushError::Conflicted(offending) => (
            reason::CHANGE_CONFLICTED,
            commit(offending),
            hint(format!(
                "Commit {} has conflicts; resolve them (`reef conflict show {}`) before publishing.",
                offending.commit,
                short(&offending.change)
            )),
        ),
        PushError::Divergent(offending) => (
            reason::CHANGE_DIVERGENT,
            commit(offending),
            with(
                "The change has several visible commits; abandon all but one before publishing."
                    .to_owned(),
                vec![
                    "reef".to_owned(),
                    "log".to_owned(),
                    "-r".to_owned(),
                    format!("change_id({})", offending.change.reverse_hex()),
                ],
            ),
        ),
        PushError::IdentityMissing(offending) => (
            reason::COMMIT_IDENTITY_MISSING,
            commit(offending),
            hint("A commit in the range has no author or committer name or email; git hosts refuse it.".to_owned()),
        ),
        PushError::AuthorDefault(offending) => (
            reason::COMMIT_AUTHOR_DEFAULT,
            commit(offending),
            with(
                "This commit was written before the daemon's [identity] was set and is authored as reef <reef@host>; reset its author first.".to_owned(),
                vec![
                    "reef".to_owned(),
                    "describe".to_owned(),
                    short(&offending.change),
                    "--reset-author".to_owned(),
                ],
            ),
        ),
        PushError::IncludesWorkingCopy {
            offending,
            workspace,
        } => {
            let id = workspace
                .strip_prefix(reef_lib::jj::workspace::REEF_WORKSPACE_PREFIX)
                .map(str::to_owned);
            let mut metadata = commit(offending);
            metadata.insert(
                "workspace".to_owned(),
                id.clone().unwrap_or_else(|| workspace.clone()),
            );
            let next = id
                .as_ref()
                .map(|id| {
                    vec![
                        "reef".to_owned(),
                        "publish".to_owned(),
                        "--workspace".to_owned(),
                        id.clone(),
                        context.revision.trim().to_owned(),
                    ]
                })
                .unwrap_or_default();
            (
                reason::INCLUDES_WORKING_COPY,
                metadata,
                with(
                    format!(
                        "Commit {} is the working copy of workspace {}, which may still be writing it; publish from that workspace, or wait until it moves on.",
                        offending.commit,
                        id.as_deref().unwrap_or(workspace)
                    ),
                    next,
                ),
            )
        }
        PushError::RangeTooLarge { max } => (
            reason::RANGE_TOO_LARGE,
            meta(&[("count", format!("more than {max}"))]),
            hint("The remote has almost none of this history; push the repository's trunk to it once with git, then publish.".to_owned()),
        ),
        PushError::NoGitBackend => (
            reason::NO_GIT_BACKEND,
            BTreeMap::new(),
            hint("This repository has no git backend, so it has no git remotes to publish to.".to_owned()),
        ),
        PushError::RemoteRequired { remotes } => {
            let next = remotes
                .first()
                .map(|first| {
                    vec![
                        "reef".to_owned(),
                        "publish".to_owned(),
                        context.revision.trim().to_owned(),
                        "--git-remote".to_owned(),
                        first.clone(),
                    ]
                })
                .unwrap_or_default();
            let text = if remotes.is_empty() {
                format!(
                    "The repository has no git remote; add one (`git -C {} remote add origin <url>`), then publish.",
                    context.root.display()
                )
            } else {
                format!(
                    "Name the git remote with --git-remote: the repository has {}.",
                    remotes.join(", ")
                )
            };
            (
                reason::GIT_REMOTE_REQUIRED,
                meta(&[("remotes", remotes.join(","))]),
                with(text, next),
            )
        }
        PushError::InvalidRemote(name) => (
            reason::INVALID_GIT_REMOTE,
            meta(&[("git_remote", name.clone())]),
            hint("Name a git remote the repository configures (`git remote`); a URL is never accepted.".to_owned()),
        ),
        PushError::RemoteNotFound { remote, remotes } => {
            let remotes = if remotes.is_empty() {
                &context.remotes
            } else {
                remotes
            };
            (
                reason::GIT_REMOTE_NOT_FOUND,
                meta(&[("git_remote", remote.clone()), ("remotes", remotes.join(","))]),
                hint(if remotes.is_empty() {
                    "The repository configures no git remote.".to_owned()
                } else {
                    format!("The repository's git remotes are {}.", remotes.join(", "))
                }),
            )
        }
        PushError::RemoteNotAllowed(remote) => (
            reason::GIT_REMOTE_NOT_ALLOWED,
            meta(&[("git_remote", remote.clone())]),
            hint(format!(
                "The daemon's [publish] remotes in {} does not list {remote}.",
                context.config_path.display()
            )),
        ),
        PushError::InvalidBranch(branch) => (
            reason::INVALID_BRANCH,
            meta(&[("branch", branch.clone())]),
            hint("A branch is 1 to 200 bytes of letters, digits, `.`, `_`, `/` and `-`, not starting with `-`, `.` or `/`.".to_owned()),
        ),
        PushError::NotPublishable { branch, why } => (
            reason::BRANCH_NOT_PUBLISHABLE,
            meta(&[("branch", branch.clone()), ("why", why.as_str().to_owned())]),
            hint(match why {
                Unpublishable::Trunk | Unpublishable::RemoteHead => format!(
                    "{branch} is the repository's trunk; publish to a review branch (omit --branch, or name another), and land with `reef land`."
                ),
                Unpublishable::Immutable => format!(
                    "{branch} on the remote points at an immutable commit; publish to another branch with --branch."
                ),
                Unpublishable::CheckedOut => format!(
                    "{branch} is checked out in the repository's git working tree; publish to another branch with --branch."
                ),
                Unpublishable::Destination => format!(
                    "{branch} is a landing destination, and only a landing moves it; publish to a review branch (omit --branch, or name another), and land with `reef land`."
                ),
            }),
        ),
        PushError::Diverged { branch, foreign } => {
            let text = if foreign.local {
                format!(
                    "The local bookmark {branch} is at {} ({}: {}), which is not part of this change. Publish to another branch with --branch, or pass --force to move it.",
                    foreign.commit, foreign.author, foreign.summary
                )
            } else {
                format!(
                    "{branch} on the remote is at {} ({}: {}), which is not part of this change. Build on it (`reef rebase --onto {branch}@<remote>`), publish to another branch with --branch, or pass --force to replace it.",
                    foreign.commit, foreign.author, foreign.summary
                )
            };
            (
                reason::BRANCH_DIVERGED,
                meta(&[
                    ("branch", branch.clone()),
                    ("remote_commit_id", foreign.commit.to_string()),
                    ("remote_change_id", foreign.change.to_string()),
                    ("remote_author", foreign.author.clone()),
                    ("remote_summary", foreign.summary.clone()),
                    ("remote_hidden", foreign.hidden.to_string()),
                ]),
                with(
                    text,
                    vec![
                        "reef".to_owned(),
                        "show".to_owned(),
                        foreign.commit.to_string(),
                    ],
                ),
            )
        }
        PushError::BranchConflicted(branch) => (
            reason::BRANCH_CONFLICTED,
            meta(&[("branch", branch.clone())]),
            with(
                format!(
                    "The remote-tracking bookmark of {branch} is conflicted; fetch it again, then publish again."
                ),
                argv(&["reef", "fetch", "--branch", branch]),
            ),
        ),
        PushError::Moved { remote, branch } => (
            reason::BRANCH_MOVED,
            meta(&[("git_remote", remote.clone()), ("branch", branch.clone())]),
            with(
                format!(
                    "{remote}/{branch} moved, or was deleted, since Reef last saw it. Fetch it, then publish again; if the branch holds someone else's work you will be asked for --force. A branch deleted on the host stays until `jj -R {root} git fetch` forgets it.",
                    root = context.root.display()
                ),
                argv(&["reef", "fetch", "--git-remote", remote, "--branch", branch]),
            ),
        ),
        PushError::OutcomeUnknown(unknown) => (
            reason::PUSH_OUTCOME_UNKNOWN,
            unknown_metadata(unknown),
            unsettled("", Some(unknown), context, ""),
        ),
        PushError::RemoteRejected { reason: why } => (
            reason::REMOTE_REJECTED,
            meta(&[("remote_reason", why.clone().unwrap_or_default())]),
            hint("The remote refused the push (a protected branch, a declined hook, or no permission to the branch); see remote_reason.".to_owned()),
        ),
        PushError::Git { failure, stderr } => match failure {
            GitFailure::Auth => (
                reason::GIT_AUTH_FAILED,
                meta(&[
                    ("git_stderr", stderr.clone()),
                    (
                        "ssh_auth_sock",
                        if context.ssh_auth_sock { "set" } else { "unset" }.to_owned(),
                    ),
                ]),
                hint(format!(
                    "The push runs in the daemon (pid {}) with its environment: SSH_AUTH_SOCK is {}. Load your key into an agent the daemon can reach, or configure a credential helper, then publish again; a daemon started from another shell has that shell's environment (`reef daemon stop`, then any reef command, restarts it from this one).",
                    context.pid,
                    if context.ssh_auth_sock { "set" } else { "unset" }
                )),
            ),
            GitFailure::Unreachable => (
                reason::GIT_UNREACHABLE,
                meta(&[("git_stderr", stderr.clone())]),
                hint("The git remote could not be reached; check the network and the remote's URL (`git remote -v`).".to_owned()),
            ),
            GitFailure::Dropped | GitFailure::Other => (
                reason::GIT_PUSH_FAILED,
                meta(&[("git_stderr", stderr.clone())]),
                hint("git push failed; git_stderr has its message.".to_owned()),
            ),
        },
        PushError::GitNotFound(path) => (
            reason::GIT_NOT_FOUND,
            BTreeMap::new(),
            hint(format!(
                "The daemon cannot run git ({path}); install git, or set [gc] git_executable in {}.",
                context.config_path.display()
            )),
        ),
        PushError::GitTooOld(_) => (
            reason::GIT_TOO_OLD,
            BTreeMap::new(),
            hint("Publishing needs git 2.42 or newer; upgrade git, or set [gc] git_executable to a newer one.".to_owned()),
        ),
        _ => return None,
    })
}

/// What is known of a push git's report did not settle, as metadata.
fn unknown_metadata(push: &UnknownPush) -> BTreeMap<String, String> {
    let mut metadata = meta(&[
        ("git_remote", push.remote.clone()),
        ("branch", push.branch.clone()),
        ("commit_id", push.commit.to_string()),
    ]);
    if let Seen::Branch(held) = &push.seen
        && held.0.iter().any(Option::is_some)
    {
        metadata.insert("remote_commit_id".to_owned(), held.to_string());
    }
    match push.cause.as_ref() {
        PushError::Git { stderr, .. } => {
            metadata.insert("git_stderr".to_owned(), stderr.clone());
        }
        PushError::RemoteRejected { reason: Some(why) } => {
            metadata.insert("remote_reason".to_owned(), why.clone());
        }
        _ => {}
    }
    metadata
}

/// The advice for a push that did not settle: `why` git ended, what the
/// remote shows, what follows, and `then` what to change. `None` for a push
/// that sent nothing.
fn unsettled(why: &str, push: Option<&UnknownPush>, context: &Context, then: &str) -> Advice {
    let Some(push) = push else {
        return Advice {
            hint: format!("{why} Nothing was sent. {then}").trim().to_owned(),
            next: Vec::new(),
        };
    };
    let at = format!("{}/{}", push.remote, push.branch);
    let commit = &push.commit;
    let refused = match push.cause.as_ref() {
        PushError::RemoteRejected { .. } => {
            "A push URL refused it, which says nothing of the others."
        }
        _ => "",
    };
    let now = match &push.seen {
        _ if push.unchanged() => {
            format!("{at} is unchanged so far, but the server may still be applying the push.")
        }
        Seen::Branch(held) => format!("{at} holds {held}, and {commit} was pushed."),
        Seen::Unreadable(_) => {
            format!("{at} could not be read, so it may or may not hold {commit}.")
        }
    };
    let (follows, next) = if context.landing {
        (
            "Reef tries again by itself; `reef landing push` tries now.".to_owned(),
            argv(&["reef", "landing", "pushes"]),
        )
    } else {
        (
            format!(
                "Fetch the branch later: once it holds {commit}, the fetch records your push. Publishing again is safe: the lease refuses a branch that moved."
            ),
            argv(&[
                "reef",
                "fetch",
                "--git-remote",
                &push.remote,
                "--branch",
                &push.branch,
            ]),
        )
    };
    let hint: Vec<&str> = [why, refused, &now, &follows, then]
        .into_iter()
        .filter(|sentence| !sentence.is_empty())
        .collect();
    Advice {
        hint: hint.join(" "),
        next,
    }
}

/// One branch's publish lock. Landing pushes (R3.17) take the same lock: one
/// push path.
pub(crate) type BranchLock = Arc<tokio::sync::Mutex<()>>;

type LockKey = (RepoId, String, String);

/// The publish locks of the process: per (repository, remote, branch).
fn locks() -> &'static Mutex<HashMap<LockKey, BranchLock>> {
    static LOCKS: std::sync::OnceLock<Mutex<HashMap<LockKey, BranchLock>>> =
        std::sync::OnceLock::new();
    LOCKS.get_or_init(Mutex::default)
}

pub(crate) fn lock_for(key: LockKey) -> BranchLock {
    let mut locks = locks()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Drop the locks nobody holds, so the map never grows past the branches
    // being published.
    locks.retain(|_, lock| Arc::strong_count(lock) > 1);
    Arc::clone(locks.entry(key).or_default())
}

/// What [`publish`] needs.
#[derive(Clone, Debug)]
pub struct PublishInput {
    /// The repository.
    pub repo: RepoId,
    /// Its thread.
    pub handle: RepoHandle,
    /// The workspace the request names.
    pub workspace: Option<WorkspaceRecord>,
    /// The email revsets' `mine()` reads.
    pub user_email: String,
    /// The repository's root.
    pub root: PathBuf,
    /// The plan's request.
    pub request: PushRequest,
    /// Who asked.
    pub agent: Option<String>,
    /// Plan only.
    pub dry_run: bool,
    /// `[publish] timeout`.
    pub timeout: Duration,
}

/// What [`publish`] did.
#[derive(Clone, Debug)]
pub struct PublishOutcome {
    /// The plan.
    pub plan: PushPlan,
    /// The published commit, as described by the plan job.
    pub info: Option<ChangeInfo>,
    /// The push; `None` for a dry run.
    pub pushed: Option<Pushed>,
    /// The record; `None` for a dry run.
    pub recorded: Option<RecordedPush>,
    /// How many snapshot rows the publish marked as having left the machine.
    pub published_rows: u64,
}

/// Plans, pushes and records `input`'s publish.
///
/// The push and the record run in a task that owns the branch's lock, so a
/// request that is cancelled (its client went away) or times out never
/// leaves a push unrecorded or its branch unlocked while git runs.
pub async fn publish(
    state: &Arc<AppState>,
    input: PublishInput,
) -> Result<PublishOutcome, PublishError> {
    let (first, info, readonly) = plan_job(state, &input).await?;
    if input.dry_run {
        return Ok(PublishOutcome {
            plan: first,
            info,
            pushed: None,
            recorded: None,
            published_rows: 0,
        });
    }
    let mut deadline = Instant::now() + input.timeout;
    let mut key = (first.remote, first.branch);
    // Planned again under the lock: a publish of the branch that ran
    // meanwhile moved what this one leases on. If that plan names another
    // branch (the revision moved to another change), its lock is taken
    // instead.
    for _ in 0..3 {
        let lock = lock_for((input.repo, key.0.clone(), key.1.clone()));
        let guard = acquire(lock, &key, deadline).await?;
        // Before the plan: an earlier push the remote turns out to hold is
        // recorded, so the plan leases on what is there. The read's time is
        // not the push's.
        let reading = Instant::now();
        settle(
            state,
            &PushTarget::of_settle(&input),
            (&key.0, &key.1),
            &readonly,
            input.timeout,
        )
        .await?;
        deadline += reading.elapsed();
        let (plan, info, readonly) = plan_job(state, &input).await?;
        if plan.remote != key.0 || plan.branch != key.1 {
            key = (plan.remote, plan.branch);
            continue;
        }
        let target = PushTarget::of_publish(&input, &plan);
        let (pushed, recorded, published_rows) =
            push_and_record(state, target, plan.clone(), readonly, guard, deadline).await?;
        return Ok(PublishOutcome {
            plan,
            info,
            pushed: Some(pushed),
            recorded: Some(recorded),
            published_rows,
        });
    }
    Err(PublishError::InProgress {
        remote: key.0,
        branch: key.1,
    })
}

/// The branch's lock, waiting at most until `deadline`.
pub(crate) async fn acquire(
    lock: BranchLock,
    key: &(String, String),
    deadline: Instant,
) -> Result<OwnedMutexGuard<()>, PublishError> {
    tokio::time::timeout_at(deadline, lock.lock_owned())
        .await
        .map_err(|_| PublishError::InProgress {
            remote: key.0.clone(),
            branch: key.1.clone(),
        })
}

/// Where a push is recorded: the repository, its thread, the operation's
/// metadata, and the request's timeout.
#[derive(Clone, Debug)]
pub(crate) struct PushTarget {
    /// The repository.
    pub(crate) repo: RepoId,
    /// Its thread.
    pub(crate) handle: RepoHandle,
    /// The record's operation.
    pub(crate) meta: OpMeta,
    /// `[publish] timeout`, for [`PublishError::Timeout`].
    pub(crate) timeout: Duration,
}

impl PushTarget {
    /// A publish's: kind `publish`, its workspace and agent.
    fn of_publish(input: &PublishInput, plan: &PushPlan) -> PushTarget {
        let mut target = PushTarget::of_settle(input);
        target.meta.description = push::publish_description(plan);
        target
    }

    /// A publish's before its plan: [`record_attempts`] names each record.
    fn of_settle(input: &PublishInput) -> PushTarget {
        let mut meta = OpMeta::new(OpKind::Publish, String::new());
        meta.workspace = input.workspace.as_ref().map(|record| record.id.as_hex());
        meta.agent = input
            .agent
            .clone()
            .or_else(|| input.workspace.as_ref().map(|record| record.owner.clone()));
        PushTarget {
            repo: input.repo,
            handle: input.handle.clone(),
            meta,
            timeout: input.timeout,
        }
    }
}

/// Pushes and records `plan` in a task that holds the branch's lock until it
/// ends, so a request that is cancelled (its client went away) never leaves
/// a push unrecorded. The one push path: publishes and landing pushes (R3.17)
/// both run here.
pub(crate) async fn push_and_record(
    state: &Arc<AppState>,
    target: PushTarget,
    plan: PushPlan,
    readonly: Arc<reef_lib::jj::ReadonlyRepo>,
    guard: OwnedMutexGuard<()>,
    deadline: Instant,
) -> Result<(Pushed, RecordedPush, u64), PublishError> {
    let state = Arc::clone(state);
    let work = crate::old_ids::spawn(async move {
        let _guard = guard;
        let pushing = {
            let (state, plan) = (Arc::clone(&state), plan.clone());
            let (repo, timeout) = (target.repo, target.timeout);
            tokio::task::spawn_blocking(move || {
                push_guarded(&state, repo, &readonly, &plan, (deadline, timeout))
            })
        };
        let pushed = pushing.await.map_err(|_| PublishError::Panicked)??;
        let (recorded, rows) =
            record(&state, &target, &plan)
                .await
                .map_err(|cause| PublishError::Unrecorded {
                    remote: plan.remote.clone(),
                    branch: plan.branch.clone(),
                    cause: Box::new(cause),
                })?;
        Ok((pushed, recorded, rows))
    });
    work.await.map_err(|_| PublishError::Panicked)?
}

/// The push under its guards: writes the attempt down, pushes, and reads the
/// branch when git's report does not settle it. Blocks on git.
fn push_guarded(
    state: &AppState,
    repo: RepoId,
    readonly: &Arc<reef_lib::jj::ReadonlyRepo>,
    plan: &PushPlan,
    (deadline, timeout): (Instant, Duration),
) -> Result<Pushed, PublishError> {
    // git says from its configuration where the push goes: nothing is sent.
    let local = state.git.step(&state.config, deadline);
    let targets = outcome::push_targets(readonly, &plan.remote, &env, &local.runner)
        .map_err(|error| guarded(error, &local, timeout))?;
    let commit = plan.commit.to_string();
    // An earlier push of this commit that may still apply.
    let open = state
        .db
        .push_attempts(repo, &plan.remote, &plan.branch)?
        .iter()
        .any(|attempt| attempt.commit_id == commit);
    state.db.put_push_attempt(&PushAttempt {
        repo_id: repo,
        git_remote: plan.remote.clone(),
        branch: plan.branch.clone(),
        commit_id: commit.clone(),
        // Strings, booleans and unit variants: serializing does not fail.
        record: serde_json::to_string(plan).unwrap_or_default(),
        started_at: Timestamp::now(),
    })?;
    let send = state.git.step(&state.config, deadline);
    let mut read_back = None;
    let confirm = || {
        // Before the read: git left by a killed guard must not push after it.
        send.sweep();
        // The read may be what the deadline left no time for.
        let step = state
            .git
            .step(&state.config, deadline.max(Instant::now() + CONFIRM));
        read_back.insert(step).runner.clone()
    };
    let exited = || send.exited();
    let pushed = push::push(
        readonly,
        plan,
        &env,
        &send.runner,
        &targets,
        exited,
        confirm,
    );
    let outcome = match pushed {
        // git's failure to run reads as any other one.
        PushOutcome::Unknown { cause, .. } if send.never_ran() => PushOutcome::NotDone(cause),
        outcome => outcome,
    };
    let (outcome, checked) = check_refusal(state, readonly, plan, &targets, outcome, open);
    // A push that changed nothing leaves nothing to look for, unless an
    // earlier one of the same commit may have. The server's refusal is kept:
    // the first copy of a push sent twice may land after it.
    let forget = matches!(&outcome, PushOutcome::NotDone(cause) if !push::refused_by_server(cause));
    if forget && !open {
        state
            .db
            .delete_push_attempt(repo, &plan.remote, &plan.branch, &commit)?;
    }
    outcome.into_result(plan).map_err(|cause| {
        if checked {
            guarded(cause, &send, timeout)
        } else {
            let note = format!(
                " Reef could not check {}/{}: it keeps the push, and records it if a later push or fetch finds {} there.",
                plan.remote, plan.branch, plan.commit
            );
            PublishError::Unchecked {
                cause,
                note: note.into(),
            }
        }
    })
}

/// Reads the branch once after a refusal that a copy of the push sent before
/// could explain: the remote's refusal, since curl sends a push again when its
/// connection closes before the answer, and git's refused lease when an
/// earlier push of the commit is `open`. At the pushed commit the push is
/// done. Returns false when the branch could not be read; the refusal stands.
/// Blocks on git.
fn check_refusal(
    state: &AppState,
    readonly: &Arc<reef_lib::jj::ReadonlyRepo>,
    plan: &PushPlan,
    targets: &PushTargets,
    outcome: PushOutcome,
    open: bool,
) -> (PushOutcome, bool) {
    let PushOutcome::NotDone(cause) = &outcome else {
        return (outcome, true);
    };
    match cause.as_ref() {
        PushError::RemoteRejected { .. } => {}
        PushError::Moved { .. } if open => {}
        _ => return (outcome, true),
    }
    let step = state
        .git
        .step(&state.config, Instant::now() + CHECK_REFUSAL);
    match outcome::read_branch(readonly, &targets.read, &plan.branch, &env, &step.runner) {
        Ok(held) if held.is(&plan.commit) => (PushOutcome::Done(Pushed::default()), true),
        Ok(_) => (outcome, true),
        Err(error) => {
            tracing::info!(git_remote = %plan.remote, branch = %plan.branch, error = %ErrorChain(&error), "cannot check the branch after a refused push");
            (outcome, false)
        }
    }
}

/// A push's failure, as what the guard says ended git when that is why, else
/// as it is.
fn guarded(error: PushError, step: &crate::git::Step, timeout: Duration) -> PublishError {
    let stopped = match error {
        PushError::Git { .. }
        | PushError::GitNotFound(_)
        | PushError::GitTooOld(_)
        | PushError::OutcomeUnknown(_) => step.stopped(),
        _ => None,
    };
    let Some(stopped) = stopped else {
        return error.into();
    };
    let push = match error {
        PushError::OutcomeUnknown(push) => Some(push),
        _ => None,
    };
    match stopped {
        Stopped::Deadline => PublishError::Timeout {
            after: timeout,
            push,
        },
        Stopped::Over(excess) => PublishError::MemoryLimit { excess, push },
        // No report of a push whose outcome is unknown says nothing: git may
        // have run.
        Stopped::NoGuard(program) => match push {
            Some(push) => PushError::OutcomeUnknown(push).into(),
            None => PublishError::GuardUnavailable(program),
        },
        Stopped::NoGit(git) => PushError::GitNotFound(git).into(),
    }
}

/// Reads `branch` on `remote` when a push of it is written down and not
/// recorded (its outcome stayed unknown, or the daemon stopped in it), and
/// records the one the remote holds. A read that fails records nothing and
/// stops nothing: the push that follows has its own answer. The caller holds
/// the branch's lock.
async fn settle(
    state: &Arc<AppState>,
    target: &PushTarget,
    (remote, branch): (&str, &str),
    readonly: &Arc<reef_lib::jj::ReadonlyRepo>,
    timeout: Duration,
) -> Result<(), PublishError> {
    if state
        .db
        .push_attempts(target.repo, remote, branch)?
        .is_empty()
    {
        return Ok(());
    }
    let held = {
        let (state, readonly) = (Arc::clone(state), Arc::clone(readonly));
        let (remote, branch) = (remote.to_owned(), branch.to_owned());
        tokio::task::spawn_blocking(move || {
            let until = Instant::now() + CONFIRM.min(timeout);
            let local = state.git.step(&state.config, until);
            let targets = outcome::push_targets(&readonly, &remote, &env, &local.runner)?;
            let read = state.git.step(&state.config, until);
            outcome::read_branch(&readonly, &targets.read, &branch, &env, &read.runner)
        })
        .await
        .map_err(|_| PublishError::Panicked)?
    };
    match held {
        Ok(held) => record_attempts(state, target, (remote, branch), &held).await,
        Err(error) => {
            tracing::info!(git_remote = %remote, branch = %branch, error = %ErrorChain(&error), "cannot read the branch for an earlier push");
            Ok(())
        }
    }
}

/// [`record_attempts`] for a fetch, which does not hold the branch's lock and
/// never waits for it: a push of the branch still running records itself.
pub(crate) async fn record_fetched(
    state: &AppState,
    target: &PushTarget,
    (remote, branch): (&str, &str),
    held: &RemoteBranch,
) -> Result<(), PublishError> {
    if state
        .db
        .push_attempts(target.repo, remote, branch)?
        .is_empty()
    {
        return Ok(());
    }
    let lock = lock_for((target.repo, remote.to_owned(), branch.to_owned()));
    let Ok(_guard) = lock.try_lock_owned() else {
        return Ok(());
    };
    record_attempts(state, target, (remote, branch), held).await
}

/// The plan `attempt` keeps. One that cannot be read is a push this daemon
/// never records, so it is warned of, once for each row.
fn kept_plan(attempt: &PushAttempt) -> Option<PushPlan> {
    static WARNED: LazyLock<Mutex<HashSet<(LockKey, String)>>> = LazyLock::new(Mutex::default);
    let error = match serde_json::from_str(&attempt.record) {
        Ok(plan) => return Some(plan),
        Err(error) => error,
    };
    let branch = (
        attempt.repo_id,
        attempt.git_remote.clone(),
        attempt.branch.clone(),
    );
    let row = (branch, attempt.commit_id.clone());
    let new = WARNED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(row);
    if new {
        tracing::warn!(git_remote = %attempt.git_remote, branch = %attempt.branch, commit_id = %attempt.commit_id, %error, "cannot read a push written down, so it is not recorded");
    }
    None
}

/// Records the push written down for `branch` whose commit `held` shows on
/// the remote, as if it had reported.
async fn record_attempts(
    state: &AppState,
    target: &PushTarget,
    (remote, branch): (&str, &str),
    held: &RemoteBranch,
) -> Result<(), PublishError> {
    let attempts = state.db.push_attempts(target.repo, remote, branch)?;
    let Some(plan) = attempts
        .iter()
        .filter_map(kept_plan)
        .find(|plan| held.is(&plan.commit))
    else {
        return Ok(());
    };
    // A commit garbage collection has since dropped cannot be recorded.
    let commit = plan.commit.clone();
    let holds = target
        .handle
        .call_async(move |head| {
            async move {
                head.refresh().await.map_err(ManagerError::from)?;
                Ok::<_, PublishError>(head.repo.holds_commit(&commit).await)
            }
            .boxed_local()
        })
        .await??;
    if holds {
        let mut target = target.clone();
        target.meta.description = match plan.mode {
            PushMode::Landing => push::push_landed_description(&plan),
            PushMode::Publish => push::publish_description(&plan),
        };
        tracing::info!(git_remote = %plan.remote, branch = %plan.branch, "the remote holds an unrecorded push; recording it");
        record(state, &target, &plan).await?;
    }
    Ok(())
}

/// The plan job on the repository thread, under the create lock shared:
/// imports git refs, then plans.
async fn plan_job(
    state: &AppState,
    input: &PublishInput,
) -> Result<
    (
        PushPlan,
        Option<ChangeInfo>,
        Arc<reef_lib::jj::ReadonlyRepo>,
    ),
    PublishError,
> {
    let create_lock = state.manager.repo_lock(input.repo);
    let _shared = create_lock.read().await;
    let workspace = input.workspace.as_ref().map(|record| record.id);
    let agent = input
        .agent
        .clone()
        .or_else(|| input.workspace.as_ref().map(|record| record.owner.clone()));
    let request = input.request.clone();
    let user_email = input.user_email.clone();
    let root = input.root.clone();
    let destinations = state.db.landing_destinations(input.repo)?;
    let manager = Arc::clone(&state.manager);
    let planned = input
        .handle
        .call_async(move |head| {
            async move {
                let import = crate::workspace::import_meta(workspace, agent.as_deref());
                let last = crate::workspace::refresh_for_write(head, &manager, &import).await?;
                // Read the git configuration as it is now: a remote added
                // since the daemon loaded the repository counts.
                let repo =
                    push::with_current_git_config(&head.repo.readonly(), head.repo.repo_path())
                        .await?;
                let jj_name = workspace.map(|id| id.jj_workspace_name());
                let scope = RevsetScope {
                    workspace: jj_name.as_deref(),
                    user_email: &user_email,
                    root: &root,
                };
                // Before the plan: its refusals (an empty or undescribed
                // change) would be about a commit without the workspace's
                // files. A revision that does not resolve is the plan's to
                // refuse.
                if let Ok(resolved) =
                    reef_lib::jj::revset::resolve_revision(&repo, &request.revision, &scope).await
                {
                    last.refuse_moved(&repo, &resolved.commit_id)
                        .await
                        .map_err(ManagerError::from)?;
                }
                let plan = push::plan_push(&repo, &request, &scope, &destinations).await?;
                let info = match Describer::new(&repo, &scope) {
                    Ok(describer) => describer.describe(&plan.commit).await.ok(),
                    Err(_) => None,
                };
                Ok::<_, PublishError>((plan, info, repo))
            }
            .boxed_local()
        })
        .await??;
    Ok(planned)
}

/// The record job, then R1.16's flag.
async fn record(
    state: &AppState,
    target: &PushTarget,
    plan: &PushPlan,
) -> Result<(RecordedPush, u64), PublishError> {
    let meta = target.meta.clone();
    // The local rows of the published changes, read before the record so
    // the repository thread can tell which of them the push carried.
    let candidates = {
        let db = Arc::clone(&state.db);
        let repo = target.repo;
        let changes: Vec<_> = plan
            .range
            .iter()
            .map(|commit| commit.change.clone())
            .collect();
        tokio::task::spawn_blocking(move || index::local_commits_of(&db, repo, &changes))
            .await
            .map_err(|_| PublishError::Panicked)??
    };
    let (recorded, commits) = {
        let create_lock = state.manager.repo_lock(target.repo);
        let _shared = create_lock.read().await;
        let plan = plan.clone();
        target
            .handle
            .call_async(move |head| {
                async move {
                    head.refresh().await.map_err(ManagerError::from)?;
                    let recorded = head.repo.record_push(&plan, &meta).await?;
                    let pushed = plan.range.iter().map(|commit| commit.commit.clone());
                    // Snapshots a describe rewrote before the push carry the
                    // pushed tree: their content left too.
                    let commits: Vec<_> =
                        match push::published_commits(&head.repo.readonly(), &candidates).await {
                            Ok(found) => pushed.chain(found).collect(),
                            Err(error) => {
                                tracing::warn!(
                                    error = %ErrorChain(&error),
                                    "cannot tell which earlier snapshots the publish carried"
                                );
                                pushed.collect()
                            }
                        };
                    Ok::<_, PublishError>((recorded, commits))
                }
                .boxed_local()
            })
            .await??
    };
    state
        .db
        .delete_push_attempts(target.repo, &plan.remote, &plan.branch)?;
    let db = Arc::clone(&state.db);
    let repo = target.repo;
    let published = tokio::task::spawn_blocking(move || index::mark_published(&db, repo, &commits))
        .await
        .map_err(|_| PublishError::Panicked)??;
    tracing::info!(
        git_remote = %plan.remote,
        branch = %plan.branch,
        update = plan.update.as_str(),
        commit_count = plan.range.len(),
        published_count = published,
        mode = ?plan.mode,
        "pushed"
    );
    Ok((recorded, published))
}

/// How long a read of the branch may take: after a push, past the request's
/// deadline; before one, out of nobody's.
const CONFIRM: Duration = Duration::from_secs(30);

/// How long the read after a refusal may take. The push has its answer, so it
/// waits less for this one.
const CHECK_REFUSAL: Duration = Duration::from_secs(10);

/// The process environment variable `name`.
pub fn env(name: &str) -> Option<OsString> {
    std::env::var_os(name)
}

/// Whether `update` writes nothing new on the remote.
pub fn is_noop(update: PushUpdate) -> bool {
    update == PushUpdate::UpToDate
}
