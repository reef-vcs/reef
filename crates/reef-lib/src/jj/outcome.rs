//! What a push did to its remote branch (R4.14, ADR 0070).
//!
//! git's own word on the ref settles it: updated or up to date is done,
//! rejected is not done, and so is a push that never ran or never got in.
//! After any other end the branch is read from where the push goes
//! ([`read_branch`]), and only one answer is safe: at the pushed commit,
//! done. An unchanged branch says nothing, for a server goes on with a push
//! after its client is gone.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use jj_lib::git::GitSubprocessOptions;
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use serde::{Deserialize, Serialize};

use super::Repo;
use super::push::{self, PushError, PushMode, PushPlan, PushUpdate, Pushed, RangeCommit};
use super::repo::CommitIdHex;

/// How git is run for one step: the program in place of the configured git,
/// and what it adds to git's environment. The daemon runs git under its
/// guard with this; the default runs the configured git as it is.
#[derive(Clone, Debug, Default)]
pub struct GitRunner {
    /// The program to run instead of `git.executable-path`.
    pub program: Option<PathBuf>,
    /// Added to the environment [`push::push_environment`] builds.
    pub environment: HashMap<OsString, OsString>,
}

impl GitRunner {
    /// `repo`'s subprocess options run through this runner, with #258's
    /// environment over the process environment `env` reads.
    pub(crate) fn options(
        &self,
        repo: &ReadonlyRepo,
        env: &dyn Fn(&str) -> Option<OsString>,
    ) -> Result<GitSubprocessOptions, PushError> {
        let mut options =
            jj_lib::git::GitSettings::from_settings(repo.settings())?.to_subprocess_options();
        options.environment = push::push_environment(env, push::core_ssh_command(repo).as_deref());
        options.environment.extend(self.environment.clone());
        if let Some(program) = &self.program {
            options.executable_path.clone_from(program);
        }
        Ok(options)
    }
}

/// A remote branch as read from the remote: its commit at each push URL,
/// `None` where there is no such branch. Nearly every remote has one URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteBranch(pub Vec<Option<CommitIdHex>>);

impl RemoteBranch {
    /// Whether every push URL has `commit` there.
    pub fn is(&self, commit: &CommitIdHex) -> bool {
        !self.0.is_empty() && self.0.iter().all(|held| held.as_ref() == Some(commit))
    }
}

impl fmt::Display for RemoteBranch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let held: Vec<&str> = self
            .0
            .iter()
            .map(|commit| {
                commit
                    .as_ref()
                    .map_or("no such branch", CommitIdHex::as_str)
            })
            .collect();
        f.write_str(&held.join(", "))
    }
}

/// What the read after a push found.
#[derive(Debug)]
pub enum Seen {
    /// The branch.
    Branch(RemoteBranch),
    /// No answer, and why.
    Unreadable(Box<PushError>),
}

impl fmt::Display for Seen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Seen::Branch(branch) => write!(f, "the remote branch holds {branch}"),
            Seen::Unreadable(_) => f.write_str("the remote could not be read"),
        }
    }
}

/// The outcome of a push.
#[derive(Debug)]
pub enum PushOutcome {
    /// The branch is at the pushed commit.
    Done(Pushed),
    /// This push changed nothing, and never will.
    NotDone(Box<PushError>),
    /// Neither can be said.
    Unknown {
        /// What is there now.
        seen: Seen,
        /// Why git's report did not settle it.
        cause: Box<PushError>,
    },
}

/// A push whose outcome is unknown, for [`PushError::OutcomeUnknown`].
#[derive(Debug)]
pub struct UnknownPush {
    /// The remote.
    pub remote: String,
    /// The branch.
    pub branch: String,
    /// The commit that was pushed.
    pub commit: CommitIdHex,
    /// What the branch was leased on: `None` for a branch that had to be new.
    pub previous: Option<CommitIdHex>,
    /// What is there now.
    pub seen: Seen,
    /// Why git's report did not settle it.
    pub cause: Box<PushError>,
}

impl UnknownPush {
    /// Whether every push URL still holds what the push leased on.
    pub fn unchanged(&self) -> bool {
        matches!(&self.seen, Seen::Branch(RemoteBranch(held))
            if held.iter().all(|held| *held == self.previous))
    }
}

impl PushOutcome {
    /// The outcome as a publish of `plan` reports it: unknown is
    /// [`PushError::OutcomeUnknown`].
    pub fn into_result(self, plan: &PushPlan) -> Result<Pushed, PushError> {
        match self {
            PushOutcome::Done(pushed) => Ok(pushed),
            PushOutcome::NotDone(cause) => Err(*cause),
            PushOutcome::Unknown { seen, cause } => {
                Err(PushError::OutcomeUnknown(Box::new(UnknownPush {
                    remote: plan.remote.clone(),
                    branch: plan.branch.clone(),
                    commit: plan.commit.clone(),
                    previous: plan.previous.clone(),
                    seen,
                    cause,
                })))
            }
        }
    }
}

/// What to give `ls-remote` to read everywhere a push of `remote` goes, one
/// for each push URL. Runs git, but not the network.
pub fn push_targets(
    repo: &Arc<ReadonlyRepo>,
    remote: &str,
    env: &dyn Fn(&str) -> Option<OsString>,
    runner: &GitRunner,
) -> Result<Vec<String>, PushError> {
    let (options, git_dir) = git_for(repo, env, runner)?;
    let listed = git(&options, &git_dir, &["remote", "-v"])?;
    Ok(targets_of(&listed, remote))
}

/// The options and git directory git runs on `repo` with.
fn git_for(
    repo: &Arc<ReadonlyRepo>,
    env: &dyn Fn(&str) -> Option<OsString>,
    runner: &GitRunner,
) -> Result<(GitSubprocessOptions, PathBuf), PushError> {
    let git_dir = jj_lib::git::get_git_backend(repo.store())
        .map_err(|_| PushError::NoGitBackend)?
        .git_repo_path()
        .to_owned();
    Ok((runner.options(repo, env)?, git_dir))
}

/// Reads `refs/heads/<branch>` from each of `targets`
/// ([`push_targets`]), with the git, environment and credentials a push uses.
/// Blocks on git.
pub fn read_branch(
    repo: &Arc<ReadonlyRepo>,
    targets: &[String],
    branch: &str,
    env: &dyn Fn(&str) -> Option<OsString>,
    runner: &GitRunner,
) -> Result<RemoteBranch, PushError> {
    let (options, git_dir) = git_for(repo, env, runner)?;
    let name = format!("refs/heads/{branch}");
    targets
        .iter()
        .map(|target| {
            let found = git(
                &options,
                &git_dir,
                &["ls-remote", "--refs", "--", target, &name],
            )?;
            Ok(found.lines().find_map(|line| {
                let (id, held) = line.split_once('\t')?;
                (held == name).then(|| id.parse().ok()).flatten()
            }))
        })
        .collect::<Result<_, _>>()
        .map(RemoteBranch)
}

/// [`push_targets`] from `git remote -v`: the remote's name, which keeps its
/// settings, unless its push URLs differ from its fetch URL.
fn targets_of(listed: &str, remote: &str) -> Vec<String> {
    let urls = |kind: &str| -> Vec<&str> {
        listed
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .filter(|(name, _)| *name == remote)
            .filter_map(|(_, rest)| Some(rest.rsplit_once(kind)?.0))
            .collect()
    };
    let (fetched, pushed) = (urls(" (fetch)"), urls(" (push)"));
    if pushed.is_empty() || pushed == fetched.iter().take(1).copied().collect::<Vec<_>>() {
        vec![remote.to_owned()]
    } else {
        pushed.into_iter().map(str::to_owned).collect()
    }
}

/// Runs git as jj runs it, and returns its stdout.
fn git(options: &GitSubprocessOptions, git_dir: &Path, args: &[&str]) -> Result<String, PushError> {
    let output = Command::new(&options.executable_path)
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "submodule.recurse=false",
        ])
        .arg("--git-dir")
        .arg(git_dir)
        .args(args)
        .env_remove("LC_ALL")
        .env_remove("LANGUAGE")
        .env("LC_MESSAGES", "C")
        .envs(&options.environment)
        .stdin(Stdio::null())
        .output()
        .map_err(|_| PushError::GitNotFound(options.executable_path.display().to_string()))?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(PushError::Git {
        failure: push::classify_stderr(&stderr),
        stderr: push::redact(&stderr),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_targets_follow_pushurl() {
        let same = "origin\t/r (fetch) [blob:none]\norigin\t/r (push)\nother\t/o (push)\n";
        assert_eq!(targets_of(same, "origin"), ["origin"]);
        let apart = "origin\thttps://h/r (fetch)\norigin\tssh://h/r (push)\norigin\t/m (push)\n";
        assert_eq!(targets_of(apart, "origin"), ["ssh://h/r", "/m"]);
    }
}

/// What recording a push needs, as the daemon keeps it until the push is
/// recorded ([`PushPlan::to_record`]).
#[derive(Serialize, Deserialize)]
struct Kept {
    landing: bool,
    forced: bool,
    remote: String,
    branch: String,
    commit: String,
    change: String,
    local_before: Option<String>,
    move_local: bool,
    /// (commit, change), newest first.
    range: Vec<(String, String)>,
}

impl PushPlan {
    /// The plan as text, for a record made later than the push: a later push
    /// or fetch that finds the commit on the remote makes it (R4.14).
    pub fn to_record(&self) -> String {
        let kept = Kept {
            landing: self.mode == PushMode::Landing,
            forced: self.local_forced || self.update == PushUpdate::Forced,
            remote: self.remote.clone(),
            branch: self.branch.clone(),
            commit: self.commit.to_string(),
            change: self.change.to_string(),
            local_before: self.local_before.as_ref().map(ToString::to_string),
            move_local: self.move_local,
            range: self
                .range
                .iter()
                .map(|one| (one.commit.to_string(), one.change.to_string()))
                .collect(),
        };
        // Strings and booleans: serializing them does not fail.
        serde_json::to_string(&kept).unwrap_or_default()
    }

    /// [`to_record`](Self::to_record) read back, with what
    /// [`Repo::record_push`](super::Repo::record_push) reads; `None` for
    /// text it did not write.
    pub fn from_record(text: &str) -> Option<PushPlan> {
        let kept: Kept = serde_json::from_str(text).ok()?;
        Some(PushPlan {
            mode: if kept.landing {
                PushMode::Landing
            } else {
                PushMode::Publish
            },
            remote: kept.remote,
            branch: kept.branch,
            commit: kept.commit.parse().ok()?,
            change: kept.change.parse().ok()?,
            previous: None,
            update: if kept.forced {
                PushUpdate::Forced
            } else {
                PushUpdate::FastForward
            },
            range: kept
                .range
                .iter()
                .map(|(commit, change)| {
                    Some(RangeCommit {
                        commit: commit.parse().ok()?,
                        change: change.parse().ok()?,
                    })
                })
                .collect::<Option<_>>()?,
            move_local: kept.move_local,
            local_before: match kept.local_before {
                Some(id) => Some(id.parse().ok()?),
                None => None,
            },
            local_forced: false,
            description: String::new(),
            base: None,
            push_url: None,
        })
    }
}

impl Repo {
    /// Whether `commit` is still in the repository's index.
    pub async fn holds_commit(&self, commit: &CommitIdHex) -> bool {
        let repo = self.readonly();
        repo.index().has_id(&commit.to_id()).await.unwrap_or(false)
    }
}
