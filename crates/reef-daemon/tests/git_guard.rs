//! The git guard (`reef_client::git_guard`, R4.14): what goes in comes out,
//! and nothing git started outlives a deadline, the memory limit, a cancel
//! or the daemon. `/bin/sh` stands in for git.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]
#![allow(
    clippy::print_stderr,
    reason = "a skip note where no sandbox can be applied"
)]

mod processes;

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use nix::unistd::Pid;
use processes::left_running;
use reef_client::git_guard::{ENV, Ended, MOST_WRITTEN, Order, Report, end_left_behind};
use tempfile::TempDir;

const GUARD: &str = env!("CARGO_BIN_EXE_reef-test-git-guard");

struct Guarded {
    tmp: TempDir,
    order: Order,
}

impl Guarded {
    fn new() -> Guarded {
        let tmp = tempfile::tempdir().unwrap();
        let order = Order {
            git: PathBuf::from("/bin/sh"),
            parent: std::process::id(),
            deadline_ms: 60_000,
            memory: 4 << 30,
            report: tmp.path().join("report"),
            cancel: tmp.path().join("cancel"),
        };
        Guarded { tmp, order }
    }

    fn command(&self, script: &str) -> Command {
        let mut command = Command::new(GUARD);
        command
            .env(ENV, serde_json::to_string(&self.order).unwrap())
            .args(["-c", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn start(&self, script: &str) -> Child {
        self.command(script).spawn().unwrap()
    }

    fn report(&self) -> Report {
        Report::read(&self.order.report)
    }
}

/// A `sleep` no other test or run starts: its length names it.
fn marked_sleep() -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    format!(
        "sleep {}.{}",
        3600 + NEXT.fetch_add(1, Ordering::Relaxed),
        std::process::id()
    )
}

fn report_text(guarded: &Guarded) -> String {
    std::fs::read_to_string(&guarded.order.report).unwrap_or_default()
}

/// Kills what a test left running, so that its failure leaves nothing.
fn clean_up(pattern: &str) {
    let _ = Command::new("pkill")
        .args(["-9", "-f", "--", pattern])
        .status();
}

fn wait_until(ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ready() {
        assert!(Instant::now() < deadline, "never ready");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A grandchild that ignores SIGTERM, and a child: both must go.
fn stubborn(sleep: &str) -> String {
    format!("sh -c 'trap \"\" TERM; {sleep}' & {sleep}; wait")
}

fn wait_for(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "{} never appeared",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The daemon reads the report to say what happened, so without one git is
/// not started.
#[test]
fn a_guard_that_cannot_write_its_report_starts_no_git() {
    let mut guarded = Guarded::new();
    guarded.order.report = guarded.tmp.path().join("gone/report");
    let ran = guarded.tmp.path().join("ran");
    let output = guarded
        .command(&format!(": > '{}'", ran.display()))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(128), "{output:?}");
    assert!(!ran.exists());
}

#[test]
fn arguments_streams_and_exit_code_pass_through() {
    let guarded = Guarded::new();
    let mut command = guarded.command("read line; echo \"$0 $1 $line\"; echo err >&2; exit 7");
    command.args(["a b", "c"]);
    let mut child = command.spawn().unwrap();
    child.stdin.take().unwrap().write_all(b"in\n").unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.stdout, b"a b c in\n");
    assert_eq!(output.stderr, b"err\n");
    assert_eq!(output.status.code(), Some(7));
    let report = guarded.report();
    assert!(report.started && report.ended.is_none(), "{report:?}");
}

#[test]
fn git_is_a_session_leader_with_no_terminal() {
    let guarded = Guarded::new();
    let mut child =
        guarded.start("echo $$; read go; (exec </dev/tty) 2>/dev/null && echo tty || echo none");
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut text = String::new();
    out.read_line(&mut text).unwrap();
    let git = Some(Pid::from_raw(text.trim().parse().unwrap()));
    assert_eq!(nix::unistd::getsid(git).ok(), git, "not its own session");
    assert_eq!(nix::unistd::getpgid(git).ok(), git, "not its own group");
    child.stdin.take().unwrap().write_all(b"go\n").unwrap();
    text.clear();
    out.read_to_string(&mut text).unwrap();
    assert_eq!(text, "none\n");
    assert!(child.wait().unwrap().success());
}

#[test]
fn a_deadline_ends_every_process() {
    let mut guarded = Guarded::new();
    guarded.order.deadline_ms = 1500;
    let sleep = marked_sleep();
    let output = guarded.start(&stubborn(&sleep)).wait_with_output().unwrap();
    assert!(!output.status.success());
    assert_eq!(guarded.report().ended, Some(Ended::Deadline));
    assert_eq!(left_running(&sleep), [0; 0]);
}

#[test]
fn the_memory_limit_ends_every_process() {
    let mut guarded = Guarded::new();
    guarded.order.memory = 100 << 20;
    let sleep = marked_sleep();
    // `tail` keeps a whole line in memory, and /dev/zero is one long line.
    let script = format!("{sleep} & head -c 2000000000 /dev/zero | tail; wait");
    let output = guarded.start(&script).wait_with_output().unwrap();
    assert!(!output.status.success());
    assert_eq!(guarded.report().ended, Some(Ended::Memory));
    assert_eq!(left_running(&sleep), [0; 0]);
}

#[test]
fn a_cancel_ends_every_process() {
    let guarded = Guarded::new();
    let sleep = marked_sleep();
    let child = guarded.start(&stubborn(&sleep));
    wait_for(&guarded.order.report);
    std::thread::sleep(Duration::from_millis(300));
    std::fs::write(&guarded.order.cancel, b"").unwrap();
    assert!(!child.wait_with_output().unwrap().status.success());
    assert_eq!(guarded.report().ended, Some(Ended::Cancelled));
    assert_eq!(left_running(&sleep), [0; 0]);
}

#[test]
fn a_signal_to_the_guard_ends_every_process() {
    let guarded = Guarded::new();
    let sleep = marked_sleep();
    let child = guarded.start(&stubborn(&sleep));
    wait_for(&guarded.order.report);
    std::thread::sleep(Duration::from_millis(300));
    nix::sys::signal::kill(
        Pid::from_raw(i32::try_from(child.id()).unwrap()),
        nix::sys::signal::Signal::SIGTERM,
    )
    .unwrap();
    assert!(!child.wait_with_output().unwrap().status.success());
    assert_eq!(guarded.report().ended, Some(Ended::Cancelled));
    assert_eq!(left_running(&sleep), [0; 0]);
}

#[test]
fn a_dead_parent_ends_every_process() {
    let mut guarded = Guarded::new();
    let order = guarded.tmp.path().join("order");
    let sleep = marked_sleep();
    // A shell stands in for the daemon: it starts the guard, then waits.
    let mut daemon = Command::new("/bin/sh")
        .args([
            "-c",
            "read go; REEF_GIT_GUARD=\"$(cat \"$1\")\" \"$2\" -c \"$3\" </dev/null >/dev/null 2>&1 & read stay",
            "daemon",
        ])
        .arg(&order)
        .arg(GUARD)
        .arg(stubborn(&sleep))
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    guarded.order.parent = daemon.id();
    std::fs::write(&order, serde_json::to_string(&guarded.order).unwrap()).unwrap();
    let mut input = daemon.stdin.take().unwrap();
    input.write_all(b"go\n").unwrap();
    wait_for(&guarded.order.report);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(guarded.report().ended, None);
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    assert_eq!(left_running(&sleep), [0; 0]);
    assert_eq!(guarded.report().ended, Some(Ended::Cancelled));
}

/// A step runs git more than once on one report: what an earlier run left
/// there says nothing of the next one.
#[test]
fn the_guard_of_a_second_run_is_killed() {
    let guarded = Guarded::new();
    let first = guarded.start("true").wait_with_output().unwrap();
    assert!(first.status.success());
    let sleep = marked_sleep();
    let mut second = guarded.start(&stubborn(&sleep));
    wait_until(|| report_text(&guarded).matches("session ").count() == 2);
    std::thread::sleep(Duration::from_millis(300));
    second.kill().unwrap();
    second.wait().unwrap();
    end_left_behind(&guarded.order.report);
    let left = left_running(&sleep);
    clean_up(&sleep);
    assert_eq!(left, [0; 0]);
}

/// With no time left, git is not started: nothing can have been sent.
#[test]
fn an_expired_deadline_never_runs_git() {
    let mut guarded = Guarded::new();
    guarded.order.deadline_ms = 0;
    let output = guarded.command("echo ran").output().unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stdout), "");
    let report = guarded.report();
    assert_eq!(report.ended, Some(Ended::Deadline), "{report:?}");
    assert_eq!(report.session, None, "{report:?}");
}

/// A git that floods the daemon is ended at a bound of its own, whatever the
/// memory limit.
#[test]
fn a_flood_ends_at_the_output_bound() {
    let mut guarded = Guarded::new();
    guarded.order.memory = u64::MAX;
    guarded.order.deadline_ms = 30_000;
    let mut child = guarded.start("yes 0123456789012345678901234567890123456789");
    let mut out = child.stdout.take().unwrap();
    let mut chunk = vec![0; 65536];
    let mut total = 0_u64;
    loop {
        match out.read(&mut chunk).unwrap() {
            0 => break,
            read => total += read as u64,
        }
        assert!(total <= MOST_WRITTEN, "no bound on what git writes");
    }
    assert!(!child.wait().unwrap().success());
    assert!(report_text(&guarded).contains("ended output"));

    // One that exits by itself just past the bound, too soon to be seen.
    let mut guarded = Guarded::new();
    guarded.order.memory = u64::MAX;
    let script = format!("head -c {} /dev/zero", MOST_WRITTEN + 1);
    let output = guarded.start(&script).wait_with_output().unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.len() as u64 <= MOST_WRITTEN);
    assert!(report_text(&guarded).contains("ended output"));
}

/// Where a sandbox refuses the guard a call, the guard still ends on time and
/// says so. A process in a sandbox cannot apply another, as on the CI runner,
/// and these do nothing there.
#[cfg(target_os = "macos")]
mod refused {
    use std::process::Output;

    use super::*;

    /// The guard over `script` with `deny` refused, waited for at most 30 s;
    /// `sleep` names what to kill should it never end.
    fn run(guarded: &Guarded, deny: &str, script: &str, sleep: &str) -> Option<Output> {
        let profile = format!("(version 1)(allow default){deny}");
        let can = Command::new("/usr/bin/sandbox-exec")
            .args(["-p", &profile, "/usr/bin/true"])
            .stderr(Stdio::null())
            .status()
            .unwrap();
        if !can.success() {
            eprintln!("skipping: a sandbox is already on, so this one cannot be applied");
            return None;
        }
        let mut child = Command::new("/usr/bin/sandbox-exec")
            .args(["-p", &profile, GUARD])
            .env(ENV, serde_json::to_string(&guarded.order).unwrap())
            .args(["-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let until = Instant::now() + Duration::from_secs(30);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= until {
                child.kill().unwrap();
                clean_up(sleep);
                panic!("the guard never ended");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Some(child.wait_with_output().unwrap())
    }

    #[test]
    fn listing() {
        let mut guarded = Guarded::new();
        guarded.order.deadline_ms = 1500;
        let sleep = marked_sleep();
        let deny = "(deny process-info-listpids)";
        let Some(output) = run(&guarded, deny, &stubborn(&sleep), &sleep) else {
            return;
        };
        let left = left_running(&sleep);
        clean_up(&sleep);
        assert!(!output.status.success());
        assert_eq!(left, [0; 0], "git's group outlived the deadline");
        assert!(report_text(&guarded).contains("refused list"));
    }

    #[test]
    fn measuring() {
        let mut guarded = Guarded::new();
        guarded.order.deadline_ms = 3000;
        guarded.order.memory = 100 << 20;
        let sleep = marked_sleep();
        let script = format!("(head -c 300000000 /dev/zero; {sleep}) | tail");
        let deny = "(deny process-info-rusage)";
        let Some(output) = run(&guarded, deny, &script, &sleep) else {
            return;
        };
        let left = left_running(&sleep);
        clean_up(&sleep);
        assert!(!output.status.success());
        assert_eq!(left, [0; 0]);
        assert_eq!(guarded.report().ended, Some(Ended::Deadline));
        assert!(report_text(&guarded).contains("refused measure"));
    }

    #[test]
    fn signals() {
        let mut guarded = Guarded::new();
        guarded.order.deadline_ms = 1500;
        let sleep = marked_sleep();
        let Some(output) = run(
            &guarded,
            "(deny signal (target others))",
            &stubborn(&sleep),
            &sleep,
        ) else {
            return;
        };
        clean_up(&sleep);
        assert!(!output.status.success());
        let report = report_text(&guarded);
        assert!(report.contains("refused signal"), "{report}");
        // git runs on: the guard must not say it is gone.
        assert!(!guarded.report().done, "{report}");
    }
}

/// `git credential-cache` leaves a daemon holding git's streams: the step
/// ends when git does, and the daemon stays, as without the guard.
#[test]
fn a_helper_left_running_does_not_hold_the_step() {
    let guarded = Guarded::new();
    let sleep = marked_sleep();
    let started = Instant::now();
    let output = guarded
        .start(&format!("{sleep} & echo done"))
        .wait_with_output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"done\n");
    assert!(started.elapsed() < Duration::from_secs(20));
    clean_up(&sleep);
}

#[test]
fn a_git_that_cannot_start_is_reported() {
    let mut guarded = Guarded::new();
    guarded.order.git = guarded.tmp.path().join("no-git");
    let output = guarded.start("true").wait_with_output().unwrap();
    assert!(!output.status.success());
    let report = guarded.report();
    assert!(report.started && report.no_git.is_some(), "{report:?}");
}
