//! The git guard (`reef_client::git_guard`, R4.14): what goes in comes out,
//! and nothing git started outlives a deadline, the memory limit, a cancel
//! or the daemon. `/bin/sh` stands in for git.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

mod processes;

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use processes::left_running;
use reef_client::git_guard::{ENV, Ended, Order, Report};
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
    let output = guarded
        .start("ps -o pgid= -p $$; echo $$; (exec </dev/tty) 2>/dev/null && echo tty || echo none")
        .wait_with_output()
        .unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    assert_eq!(lines[0], lines[1], "not its own group: {text}");
    assert_eq!(lines[2], "none", "{text}");
}

#[test]
fn a_deadline_ends_every_process() {
    let mut guarded = Guarded::new();
    guarded.order.deadline_ms = 1500;
    let sleep = marked_sleep();
    let output = guarded.start(&stubborn(&sleep)).wait_with_output().unwrap();
    assert!(!output.status.success());
    assert_eq!(guarded.report().ended, Some(Ended::Deadline));
    assert_eq!(left_running(&sleep), Vec::<String>::new());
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
    assert_eq!(left_running(&sleep), Vec::<String>::new());
}

#[test]
fn an_endless_stream_counts_against_the_limit() {
    let mut guarded = Guarded::new();
    guarded.order.memory = 50 << 20;
    let mut child = guarded.start("yes 0123456789012345678901234567890123456789");
    let mut out = child.stdout.take().unwrap();
    let mut chunk = vec![0; 65536];
    let mut total = 0_u64;
    loop {
        match out.read(&mut chunk).unwrap() {
            0 => break,
            read => total += read as u64,
        }
    }
    assert!(!child.wait().unwrap().success());
    assert_eq!(guarded.report().ended, Some(Ended::Memory));
    assert!(total < 150 << 20, "{total} bytes came through");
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
    assert_eq!(left_running(&sleep), Vec::<String>::new());
}

#[test]
fn a_signal_to_the_guard_ends_every_process() {
    let guarded = Guarded::new();
    let sleep = marked_sleep();
    let child = guarded.start(&stubborn(&sleep));
    wait_for(&guarded.order.report);
    std::thread::sleep(Duration::from_millis(300));
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(i32::try_from(child.id()).unwrap()),
        nix::sys::signal::Signal::SIGTERM,
    )
    .unwrap();
    assert!(!child.wait_with_output().unwrap().status.success());
    assert_eq!(guarded.report().ended, Some(Ended::Cancelled));
    assert_eq!(left_running(&sleep), Vec::<String>::new());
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
    assert_eq!(left_running(&sleep), Vec::<String>::new());
    assert_eq!(guarded.report().ended, Some(Ended::Cancelled));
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
    let _ = Command::new("pkill").args(["-f", &sleep]).status();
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
