//! The git a fetch or push runs (R4.14, ADR 0070): each step goes through
//! the guard (`reef_client::git_guard`, a mode of the `reef` binary), and
//! what the guard reports, never git's words, says why git was ended.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use reef_client::git_guard::{self, Ended, Order, Report};
use reef_lib::jj::outcome::GitRunner;
use tokio::time::Instant;

use crate::config::Config;

/// Under the state directory: the guards' reports and the cancel file.
const DIR: &str = "git-guard";

/// What the daemon runs git under.
#[derive(Debug)]
pub struct Guards {
    /// `reef` beside the daemon, read at start: the running binary's path
    /// can change under it.
    beside: PathBuf,
    dir: PathBuf,
    next: AtomicU64,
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
            dir,
            next: AtomicU64::new(0),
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

    /// One run of git, ended at `deadline`.
    pub(crate) fn step(&self, config: &Config, deadline: Instant) -> Step {
        let number = self.next.fetch_add(1, Ordering::Relaxed);
        let report = self.dir.join(format!("{number}.report"));
        let git = PathBuf::from(&config.file.gc.git_executable);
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
            memory,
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

/// Why git did not run to its own end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Stopped {
    /// It reached the deadline.
    Deadline,
    /// It held more than `[git] memory_limit`, here in bytes.
    Memory(u64),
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
    memory: u64,
}

impl Step {
    /// Ends what this step's guard left running because it was killed.
    pub(crate) fn sweep(&self) {
        git_guard::end_left_behind(&self.report);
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
            return Some(Stopped::NoGit(self.git.display().to_string()));
        }
        match report.ended? {
            Ended::Deadline => Some(Stopped::Deadline),
            Ended::Memory => Some(Stopped::Memory(self.memory)),
            Ended::Cancelled => None,
        }
    }
}

impl Drop for Step {
    fn drop(&mut self) {
        self.sweep();
        let _ = std::fs::remove_file(&self.report);
    }
}
