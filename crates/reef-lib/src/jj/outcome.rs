//! What a push did to its remote branch (R4.14, ADR 0070): read from the
//! remote itself, never guessed from git's words.
//!
//! The daemon reads the branch before it pushes ([`read_branch`]). A push
//! that reports the ref settles the outcome; any other end reads the branch
//! again and [`PushOutcome::judge`] decides.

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

/// The outcome of a push, with `D` what a done one carries and `C` why the
/// other two did not report it.
#[derive(Debug)]
pub enum PushOutcome<D = Pushed, C = Box<PushError>> {
    /// The branch is at the pushed commit.
    Done(D),
    /// The branch was not updated.
    NotDone(C),
    /// Neither can be said.
    Unknown {
        /// What is there now.
        seen: Seen,
        /// Why the push gave no report.
        cause: C,
    },
}

impl PushOutcome<(), ()> {
    /// The one rule for a push that gave no report: the branch at the pushed
    /// commit is done, unchanged since `before` is not done, and anything
    /// else, or no answer, is unknown.
    pub fn judge(pushed: &CommitIdHex, before: &RemoteBranch, seen: Seen) -> Self {
        match seen {
            Seen::Branch(now) if now.is(pushed) => PushOutcome::Done(()),
            Seen::Branch(now) if now == *before => PushOutcome::NotDone(()),
            seen => PushOutcome::Unknown { seen, cause: () },
        }
    }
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
    /// What is there now.
    pub seen: Seen,
    /// Why the push gave no report.
    pub cause: Box<PushError>,
}

impl PushOutcome {
    /// The outcome as a publish reports it: unknown is
    /// [`PushError::OutcomeUnknown`], naming `remote`, `branch` and `commit`.
    pub fn into_result(
        self,
        remote: &str,
        branch: &str,
        commit: &CommitIdHex,
    ) -> Result<Pushed, PushError> {
        match self {
            PushOutcome::Done(pushed) => Ok(pushed),
            PushOutcome::NotDone(cause) => Err(*cause),
            PushOutcome::Unknown { seen, cause } => {
                Err(PushError::OutcomeUnknown(Box::new(UnknownPush {
                    remote: remote.to_owned(),
                    branch: branch.to_owned(),
                    commit: commit.clone(),
                    seen,
                    cause,
                })))
            }
        }
    }
}

/// Reads `refs/heads/<branch>` from where a push to `remote` goes, with the
/// git, environment and credentials a push uses. Blocks on git.
pub fn read_branch(
    repo: &Arc<ReadonlyRepo>,
    remote: &str,
    branch: &str,
    env: &dyn Fn(&str) -> Option<OsString>,
    runner: &GitRunner,
) -> Result<RemoteBranch, PushError> {
    let git_dir = jj_lib::git::get_git_backend(repo.store())
        .map_err(|_| PushError::NoGitBackend)?
        .git_repo_path()
        .to_owned();
    let options = runner.options(repo, env)?;
    let listed = git(&options, &git_dir, &["remote", "-v"])?;
    let name = format!("refs/heads/{branch}");
    push_targets(&listed, remote)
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

/// The branch a fetch from `remote` just read as `commit`, as
/// [`read_branch`] would give it; `None` when a push of `remote` goes
/// somewhere else than the fetch read, so it says nothing. Runs git, but
/// not the network.
pub fn fetched_branch(
    repo: &Arc<ReadonlyRepo>,
    remote: &str,
    commit: Option<CommitIdHex>,
    env: &dyn Fn(&str) -> Option<OsString>,
    runner: &GitRunner,
) -> Option<RemoteBranch> {
    let git_dir = jj_lib::git::get_git_backend(repo.store())
        .ok()?
        .git_repo_path()
        .to_owned();
    let options = runner.options(repo, env).ok()?;
    let listed = git(&options, &git_dir, &["remote", "-v"]).ok()?;
    (push_targets(&listed, remote) == [remote]).then(|| RemoteBranch(vec![commit]))
}

/// What to give `ls-remote` to read where a push of `remote` goes, from `git
/// remote -v`: the remote's name, which keeps its settings, unless its push
/// URLs differ from its fetch URL.
fn push_targets(listed: &str, remote: &str) -> Vec<String> {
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

    fn id(byte: u8) -> CommitIdHex {
        format!("{byte:02x}").repeat(20).parse().unwrap()
    }

    #[test]
    fn the_rule() {
        let (old, new, other) = (id(1), id(2), id(3));
        let before = RemoteBranch(vec![Some(old.clone())]);
        let judge = |now: Option<&CommitIdHex>| {
            let seen = Seen::Branch(RemoteBranch(vec![now.cloned()]));
            PushOutcome::judge(&new, &before, seen)
        };
        assert!(matches!(judge(Some(&new)), PushOutcome::Done(())));
        assert!(matches!(judge(Some(&old)), PushOutcome::NotDone(())));
        assert!(matches!(judge(Some(&other)), PushOutcome::Unknown { .. }));
        assert!(matches!(judge(None), PushOutcome::Unknown { .. }));
        let lost = Seen::Unreadable(Box::new(PushError::NoGitBackend));
        assert!(matches!(
            PushOutcome::judge(&new, &before, lost),
            PushOutcome::Unknown { .. }
        ));
        // Two push URLs: done only where both have it.
        let before = RemoteBranch(vec![Some(old.clone()), None]);
        let half = Seen::Branch(RemoteBranch(vec![Some(new.clone()), None]));
        assert!(matches!(
            PushOutcome::judge(&new, &before, half),
            PushOutcome::Unknown { .. }
        ));
    }

    #[test]
    fn push_targets_follow_pushurl() {
        let same = "origin\t/r (fetch) [blob:none]\norigin\t/r (push)\nother\t/o (push)\n";
        assert_eq!(push_targets(same, "origin"), ["origin"]);
        let apart = "origin\thttps://h/r (fetch)\norigin\tssh://h/r (push)\norigin\t/m (push)\n";
        assert_eq!(push_targets(apart, "origin"), ["ssh://h/r", "/m"]);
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
