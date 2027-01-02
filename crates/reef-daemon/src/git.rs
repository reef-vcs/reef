//! The git a fetch or push runs (R4.14, ADR 0070): each step goes through
//! the guard (`reef_client::git_guard`, a mode of the `reef` binary), and
//! what the guard reports, never git's words, says why git was ended.
//!
//! Where no git program is found, a fetch runs Reef's own git code
//! (`reef_lib::git_wire`) in its place, as this daemon's binary under the
//! same guard.

use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use reef_client::git_guard::{self, Ended, Order, Report};
use reef_lib::jj::outcome::GitRunner;
use tokio::time::Instant;

use crate::config::{ByteSize, Config};

/// Under the state directory: the guards' reports and the cancel file.
const DIR: &str = "git-guard";

/// What the daemon runs git under.
#[derive(Debug)]
pub struct Guards {
    /// `reef` beside the daemon, read at start: the running binary's path
    /// can change under it.
    beside: PathBuf,
    /// This daemon's binary, read at start for the same reason: it runs
    /// Reef's own fetch.
    own: PathBuf,
    dir: PathBuf,
    next: AtomicU64,
    /// That a refusal was logged: once is enough.
    said: Arc<AtomicBool>,
}

impl Guards {
    /// The guards of a daemon starting with `config`; an earlier daemon's
    /// files are removed.
    pub(crate) fn new(config: &Config) -> Guards {
        let beside = config.git_guard.clone().unwrap_or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|exe| Some(exe.parent()?.join("reef")))
                .unwrap_or_else(|| PathBuf::from("reef"))
        });
        let dir = config.paths.state_dir.join(DIR);
        let _ = std::fs::remove_dir_all(&dir);
        if let Err(error) = std::fs::create_dir_all(&dir) {
            tracing::warn!(dir = %dir.display(), %error, "cannot create the git guard's directory; fetch and push will fail");
        }
        Guards {
            beside,
            own: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("reef-daemon")),
            dir,
            next: AtomicU64::new(0),
            said: Arc::default(),
        }
    }

    /// The `reef` to run as a guard: the one beside the daemon while it is
    /// there, else the one on `PATH`.
    fn program(&self) -> PathBuf {
        if self.beside.is_file() {
            return self.beside.clone();
        }
        std::env::var_os("PATH")
            .and_then(|path| {
                std::env::split_paths(&path)
                    .map(|dir| dir.join("reef"))
                    .find(|candidate| candidate.is_file())
            })
            .unwrap_or_else(|| self.beside.clone())
    }

    /// Whether Reef's own git code stands in for git: the person named no
    /// git of their own, and the daemon's `PATH` has none.
    pub(crate) fn uses_own_git(config: &Config) -> bool {
        config.file.gc.git_executable == "git" && !git_installed(&|name| std::env::var_os(name))
    }

    /// One run of git, ended at `deadline`.
    pub(crate) fn step(&self, config: &Config, deadline: Instant) -> Step {
        let git = PathBuf::from(&config.file.gc.git_executable);
        self.guarded(config, deadline, git, false)
    }

    /// One run of Reef's own git code, under the same bounds.
    pub(crate) fn own_step(&self, config: &Config, deadline: Instant) -> Step {
        self.guarded(config, deadline, self.own.clone(), true)
    }

    fn guarded(&self, config: &Config, deadline: Instant, git: PathBuf, own: bool) -> Step {
        let number = self.next.fetch_add(1, Ordering::Relaxed);
        let report = self.dir.join(format!("{number}.report"));
        let memory = config.file.git.memory_limit.0;
        let order = Order {
            git: git.clone(),
            parent: std::process::id(),
            deadline_ms: u64::try_from(
                deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis(),
            )
            .unwrap_or(u64::MAX),
            memory,
            report: report.clone(),
            cancel: self.cancel_file(),
        };
        // An order of paths and numbers; only a path that is not UTF-8 fails,
        // and then the guard is given none and does not start.
        let order = serde_json::to_string(&order).unwrap_or_default();
        Step {
            runner: GitRunner {
                program: Some(self.program()),
                environment: [(git_guard::ENV.into(), order.into())].into(),
            },
            report,
            git,
            own,
            memory,
            said: Arc::clone(&self.said),
        }
    }

    fn cancel_file(&self) -> PathBuf {
        self.dir.join("cancel")
    }

    /// Ends every git running under a guard, and any started after: the
    /// daemon is stopping.
    pub(crate) fn stop(&self) {
        if let Err(error) = std::fs::write(self.cancel_file(), b"") {
            tracing::warn!(%error, "cannot tell git's guards to stop");
        }
    }
}

/// Which bound git passed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Excess {
    /// Its processes held more than `[git] memory_limit`, in bytes.
    Held(u64),
    /// It wrote the daemon more than [`git_guard::MOST_WRITTEN`].
    Wrote,
}

impl Excess {
    /// The bound, as an error's metadata names it.
    pub(crate) fn metadata(self) -> (&'static str, String) {
        match self {
            Excess::Held(limit) => ("memory_limit", ByteSize(limit).to_string()),
            Excess::Wrote => (
                "output_limit",
                ByteSize(git_guard::MOST_WRITTEN).to_string(),
            ),
        }
    }
}

impl fmt::Display for Excess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (name, bound) = self.metadata();
        match name {
            "memory_limit" => write!(f, "git held more than {bound}"),
            _ => write!(f, "git wrote more than {bound}"),
        }
    }
}

/// Why git did not run to its own end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Stopped {
    /// It reached the deadline.
    Deadline,
    /// It passed a bound.
    Over(Excess),
    /// The guard did not run: `reef` is missing, or too old.
    NoGuard(PathBuf),
    /// The guard ran and could not start git.
    NoGit(String),
}

/// One run of git under the guard.
#[derive(Debug)]
pub(crate) struct Step {
    /// What reef-lib runs git with.
    pub(crate) runner: GitRunner,
    report: PathBuf,
    git: PathBuf,
    own: bool,
    memory: u64,
    said: Arc<AtomicBool>,
}

impl Step {
    /// The guarded command, for a step that starts it itself.
    pub(crate) fn command(&self) -> std::process::Command {
        let program = self.runner.program.as_deref().unwrap_or(Path::new("reef"));
        let mut command = std::process::Command::new(program);
        command.envs(&self.runner.environment);
        command
    }

    /// Where Reef's own git code writes its answer.
    pub(crate) fn response(&self) -> PathBuf {
        self.report.with_extension("response")
    }

    /// Ends what this step's guard left running because it was killed.
    pub(crate) fn sweep(&self) {
        git_guard::end_left_behind(&self.report);
    }

    /// Whether git surely never ran: the guard says it could not start it,
    /// or ended before it did. No report is no answer.
    pub(crate) fn never_ran(&self) -> bool {
        let report = Report::read(&self.report);
        report.no_git.is_some() || report.not_run
    }

    /// Whether git ran to its own end under the guard, so that what it
    /// printed is its own account. Not so when the guard ended it, or was
    /// killed, or left no report.
    pub(crate) fn exited(&self) -> bool {
        Report::read(&self.report).exited
    }

    /// After git failed: why, when the failure is not git's own. `None` also
    /// when the daemon's stop ended it.
    pub(crate) fn stopped(&self) -> Option<Stopped> {
        let report = Report::read(&self.report);
        if !report.started {
            let program = self.runner.program.as_deref().unwrap_or(Path::new("reef"));
            return Some(Stopped::NoGuard(program.to_owned()));
        }
        if report.no_git.is_some() {
            // Reef's own git code is the daemon's binary: without it, what
            // the guard runs under is gone, not git.
            return Some(if self.own {
                Stopped::NoGuard(self.git.clone())
            } else {
                Stopped::NoGit(self.git.display().to_string())
            });
        }
        match report.ended? {
            Ended::Deadline => Some(Stopped::Deadline),
            Ended::Memory => Some(Stopped::Over(Excess::Held(self.memory))),
            Ended::Output => Some(Stopped::Over(Excess::Wrote)),
            Ended::Cancelled => None,
        }
    }
}

impl Drop for Step {
    fn drop(&mut self) {
        self.sweep();
        let refused = Report::read(&self.report).refused;
        if !refused.is_empty() && !self.said.swap(true, Ordering::Relaxed) {
            let refused: Vec<&str> = refused.iter().map(|what| what.word()).collect();
            tracing::warn!(
                refused = refused.join(", "),
                "the system refuses the git guard what it needs, as a sandbox does: [git] memory_limit is off, and what git starts may outlive a timeout"
            );
        }
        let _ = std::fs::remove_file(&self.report);
    }
}

/// Whether a git program is found on `PATH`.
fn git_installed(env: &dyn Fn(&str) -> Option<OsString>) -> bool {
    // With no `PATH` at all the system still looks in its own places.
    if env("PATH").is_none() {
        return true;
    }
    match reef_lib::git_wire::on_path("git", env) {
        None => false,
        // On macOS this one only asks to install the developer tools, until
        // they are there.
        Some(git) => {
            !(cfg!(target_os = "macos") && git == Path::new("/usr/bin/git")) || developer_tools()
        }
    }
}

/// Whether macOS has developer tools; asking shows no dialog.
fn developer_tools() -> bool {
    static FOUND: AtomicBool = AtomicBool::new(false);
    FOUND.load(Ordering::Relaxed) || {
        let found = std::process::Command::new("/usr/bin/xcode-select")
            .arg("-p")
            .output()
            .map_or(true, |output| output.status.success());
        FOUND.store(found, Ordering::Relaxed);
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_is_installed_when_the_path_has_it() {
        let dir = tempfile::tempdir().unwrap();
        let found = |path: Option<&Path>| {
            git_installed(&|name| {
                assert_eq!(name, "PATH");
                path.map(|path| path.as_os_str().to_owned())
            })
        };
        assert!(!found(Some(dir.path())));
        assert!(found(None), "the system still finds its own");
        let git = dir.path().join("git");
        std::fs::write(&git, "").unwrap();
        assert!(!found(Some(dir.path())), "not a program");
        std::fs::set_permissions(&git, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        assert!(found(Some(dir.path())));
    }
}
