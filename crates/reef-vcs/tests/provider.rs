//! `reef ws provider` and `reef ws renew --follow` against a daemon
//! (R2.26). Numbered as the brief numbers them; tests 1 to 5 are unit
//! tests in `src/cli/provider.rs` and `src/cli/holder.rs`.
//!
//! Each test runs a [`TestDaemon`] in this process with a `small`
//! synthetic repository and short leases (`lease.default = 4s`, `grace =
//! 2s`, `heartbeat = 1s`, `tick = 500ms`), and the `reef` binary against
//! its socket with `--no-autostart`. Holders are `sleep` processes the
//! test starts and kills; every one is killed when the test ends, so no
//! follower outlives it.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

mod common;

use std::path::{Path, PathBuf};
use std::process::{Child, Output, Stdio};
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use reef_daemon::config::Config;
use reef_daemon::testing::{SyntheticRepo, TestDaemon};
use reef_testing::synth::Preset;
use serde_json::{Value, json};

/// How long a follower may take to start and renew once, on a busy
/// machine running several daemons.
const RECORD_WITHIN: Duration = Duration::from_secs(15);
/// The lease of a held workspace: long enough that a follower slow to
/// start on a busy machine still renews it in time (a 4 s lease and 2 s
/// grace were not, with several daemons and debug builds at once).
const HELD_LEASE: &str = "15s";

fn short_leases(config: &mut Config) {
    let lease = &mut config.file.lease;
    lease.default = Duration::from_secs(4);
    lease.max = Duration::from_secs(60);
    lease.grace = Duration::from_secs(2);
    lease.heartbeat = Duration::from_secs(1);
    lease.tick = Duration::from_millis(500);
}

async fn daemon() -> (TestDaemon, SyntheticRepo) {
    TestDaemon::with_synthetic_repo_and(Preset::Small, short_leases).await
}

/// `reef --no-autostart` against `daemon`, with a clean environment and
/// stdin from `/dev/null`.
fn reef(daemon: &TestDaemon) -> std::process::Command {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_reef"));
    for var in [
        "REEF_SOCKET",
        "REEF_CONFIG",
        "REEF_LOG",
        "RUST_LOG",
        "REEF_LOG_FORMAT",
        "REEF_AGENT",
        "REEF_MODEL",
        "REEF_TASK",
        "AI_AGENT",
        "CLAUDECODE",
        "CLAUDE_CODE_SESSION_ID",
        "REEF_WORKSPACE",
        "REEF_REMOTE",
        "CARGO_MAKEFLAGS",
        "MAKEFLAGS",
        "MFLAGS",
    ] {
        command.env_remove(var);
    }
    command
        .env("REEF_STATE_DIR", daemon.state_dir())
        .arg("--no-autostart")
        .stdin(Stdio::null());
    command
}

/// Runs `reef <args>` to completion off the runtime's worker threads,
/// which the in-process daemon needs.
async fn run(daemon: &TestDaemon, args: &[&str]) -> Output {
    let mut command = reef(daemon);
    command.args(args);
    finish(command).await
}

async fn finish(mut command: std::process::Command) -> Output {
    tokio::task::spawn_blocking(move || command.output().unwrap())
        .await
        .unwrap()
}

/// `reef -o json <args>`, which must succeed, as JSON.
async fn ok(daemon: &TestDaemon, args: &[&str]) -> Value {
    let mut line = vec!["-o", "json"];
    line.extend_from_slice(args);
    let output = run(daemon, &line).await;
    assert!(
        output.status.success(),
        "reef {line:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    common::schema::check(&line, &output);
    serde_json::from_slice(&output.stdout).unwrap()
}

/// `reef -o json <args>`, which must fail with `code`: its error object.
async fn fails(daemon: &TestDaemon, args: &[&str], code: i32) -> Value {
    let mut line = vec!["-o", "json"];
    line.extend_from_slice(args);
    let output = run(daemon, &line).await;
    assert_eq!(
        output.status.code(),
        Some(code),
        "reef {line:?}: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    common::schema::check(&line, &output);
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    value["error"].clone()
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

/// Processes standing in for a program's sessions, killed on drop.
#[derive(Default)]
struct Holders(Vec<Child>);

impl Holders {
    fn spawn(&mut self) -> i32 {
        let child = std::process::Command::new("sleep")
            .arg("600")
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let pid = i32::try_from(child.id()).unwrap();
        self.0.push(child);
        pid
    }

    fn kill(&mut self, pid: i32) {
        if let Some(child) = self
            .0
            .iter_mut()
            .find(|child| child.id() == pid.unsigned_abs())
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for Holders {
    fn drop(&mut self) {
        for child in &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Every follower a test's daemon has a record of, killed on drop, so a
/// failed test leaks none.
struct Followers(PathBuf);

impl Followers {
    fn of(daemon: &TestDaemon) -> Self {
        Self(daemon.state_dir().join("holders"))
    }
}

impl Drop for Followers {
    fn drop(&mut self) {
        let Ok(entries) = std::fs::read_dir(&self.0) else {
            return;
        };
        for entry in entries.filter_map(Result::ok) {
            let pid = std::fs::read(entry.path())
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .and_then(|record| record["follower"]["pid"].as_i64())
                .and_then(|pid| i32::try_from(pid).ok());
            if let Some(pid) = pid.filter(|pid| *pid > 1) {
                let _ = kill(Pid::from_raw(pid), Signal::SIGKILL);
            }
        }
    }
}

/// A record of `id`'s, any follower's.
fn record(daemon: &TestDaemon, id: &str) -> Option<Value> {
    let entries = std::fs::read_dir(daemon.state_dir().join("holders")).ok()?;
    entries.filter_map(Result::ok).find_map(|entry| {
        let name = entry.file_name().to_string_lossy().into_owned();
        let json = Path::new(&name)
            .extension()
            .is_some_and(|extension| extension == "json");
        if !(name.starts_with(&format!("{id}.")) && json) {
            return None;
        }
        serde_json::from_slice(&std::fs::read(entry.path()).ok()?).ok()
    })
}

fn running(pid: i64) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    // A zombie answers kill(0), so its status tells it apart.
    kill(Pid::from_raw(pid), None).is_ok() && !zombie(pid)
}

/// Whether `pid` is a zombie, from the kernel. Not `ps`: macOS's is setuid
/// root, which a sandboxed test (the self-hosted runner's) cannot exec.
#[cfg(target_os = "macos")]
fn zombie(pid: i32) -> bool {
    let mut bsd = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = i32::try_from(size_of::<libc::proc_bsdinfo>()).unwrap();
    #[allow(
        unsafe_code,
        reason = "proc_pidinfo writes at most `size` bytes into the buffer it is given"
    )]
    let (written, bsd) = unsafe {
        let written = libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            bsd.as_mut_ptr().cast(),
            size,
        );
        (written, bsd.assume_init())
    };
    written == size && bsd.pbi_status == libc::SZOMB
}

/// Whether `pid` is a zombie: `/proc/<pid>/stat`'s state, after the
/// parenthesized name.
#[cfg(not(target_os = "macos"))]
fn zombie(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rsplit_once(')')
            .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z'))
    })
}

/// The logs of `id`'s followers, any follower's, by name.
fn logs(daemon: &TestDaemon, id: &str) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(daemon.state_dir().join("logs")) else {
        return Vec::new();
    };
    let mut logs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            name.starts_with(&format!("follower-{id}"))
                && Path::new(&name)
                    .extension()
                    .is_some_and(|extension| extension == "log")
        })
        .map(|entry| entry.path())
        .collect();
    logs.sort();
    logs
}

/// What `id`'s followers' logs say.
fn said(daemon: &TestDaemon, id: &str) -> String {
    logs(daemon, id)
        .iter()
        .filter_map(|log| std::fs::read_to_string(log).ok())
        .collect()
}

/// Waits for a follower's record of `id`, showing its log if none comes.
async fn wait_record(daemon: &TestDaemon, id: &str) {
    let deadline = Instant::now() + RECORD_WITHIN;
    while record(daemon, id).is_none() {
        assert!(
            Instant::now() < deadline,
            "no holder record for {id} within {RECORD_WITHIN:?}; follower log: {}",
            said(daemon, id)
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Waits up to `within` for `done`.
async fn until(within: Duration, what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + within;
    while !done() {
        assert!(Instant::now() < deadline, "not within {within:?}: {what}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn inspect(daemon: &TestDaemon, id: &str) -> Value {
    ok(daemon, &["ws", "inspect", "--no-snapshot", id]).await
}

/// Waits for `id` to reach `state`.
async fn until_state(daemon: &TestDaemon, id: &str, state: &str, within: Duration) -> Value {
    let deadline = Instant::now() + within;
    loop {
        let ws = inspect(daemon, id).await;
        if ws["state"] == state {
            return ws;
        }
        assert!(Instant::now() < deadline, "{id} not {state}: {ws}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

// 6
#[tokio::test(flavor = "multi_thread")]
async fn create_attach_release() {
    let (daemon, repo) = daemon().await;
    let _followers = Followers::of(&daemon);
    let mut holders = Holders::default();
    let holder = holders.spawn();
    let pid = holder.to_string();
    let create = [
        "ws",
        "provider",
        "create",
        "--repo",
        &repo.id,
        "--name",
        "t1",
        "--lease",
        HELD_LEASE,
        "--hold-while",
        &pid,
    ];
    let created = ok(&daemon, &create).await;
    assert_eq!(created["contract"], 1, "{created}");
    assert_eq!(created["attached"], false);
    // #271 test 18: the build limit's variables, for the adapter to set.
    assert!(
        created["env"]["CARGO_MAKEFLAGS"]
            .as_str()
            .is_some_and(|flags| flags.contains("--jobserver-auth=fifo:")),
        "{created}"
    );
    assert_eq!(created["holder"]["pid"], holder);
    assert!(text(&created["owner"]).ends_with(":t1"), "{created}");
    assert_eq!(created["purpose"], "t1");
    let path = PathBuf::from(text(&created["path"]));
    assert!(path.is_dir() && !path.starts_with(&repo.root), "{path:?}");
    let id = text(&created["workspace_id"]);
    let follower = created["holder"]["follower_pid"].as_i64().unwrap();

    // The follower records itself after its first renewal, and keeps
    // the lease moving.
    wait_record(&daemon, &id).await;
    let first = text(&inspect(&daemon, &id).await["lease"]["expires_at"]);
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let later = text(&inspect(&daemon, &id).await["lease"]["expires_at"]);
    assert!(later > first, "{first} then {later}");

    // The same name: the same workspace, and no second follower.
    let again = ok(&daemon, &create).await;
    assert_eq!(again["workspace_id"], created["workspace_id"]);
    assert_eq!(again["attached"], true);
    assert_eq!(again["holder"]["follower_pid"], follower);

    let released = ok(&daemon, &["ws", "provider", "release", "--workspace", &id]).await;
    assert_eq!(released["released"], true, "{released}");
    assert_eq!(released["snapshot_taken"], true);
    until(Duration::from_secs(2), "the follower to exit", || {
        !running(follower)
    })
    .await;
    assert!(record(&daemon, &id).is_none());

    // Again by id: not an error. By path: gone.
    let twice = ok(&daemon, &["ws", "provider", "release", "--workspace", &id]).await;
    assert_eq!(twice["released"], false, "{twice}");
    assert_eq!(twice["state"], "released");
    let by_path = path.display().to_string();
    fails(
        &daemon,
        &["ws", "provider", "release", "--workspace", &by_path],
        3,
    )
    .await;
}

// #322: a release a crash interrupted leaves the workspace `releasing`.
// The provider's release finishes it, as `reef ws release` does, instead
// of reporting it already releasing until the lease ends.
#[tokio::test(flavor = "multi_thread")]
async fn release_finishes_an_interrupted_release() {
    let (daemon, repo) = daemon().await;
    let created = ok(
        &daemon,
        &["ws", "create", "--repo", &repo.id, "--lease", "60s"],
    )
    .await;
    let id = text(&created["id"]);
    daemon
        .handle
        .state()
        .manager
        .strand_releasing(id.parse().unwrap())
        .await
        .unwrap();
    assert_eq!(inspect(&daemon, &id).await["state"], "releasing");

    let released = ok(&daemon, &["ws", "provider", "release", "--workspace", &id]).await;
    assert_eq!(released["released"], true, "{released}");
    assert_eq!(released["state"], "released");
    assert_eq!(inspect(&daemon, &id).await["state"], "released");
}

// 7
#[tokio::test(flavor = "multi_thread")]
async fn holder_death_reclaims() {
    let (daemon, repo) = daemon().await;
    let _followers = Followers::of(&daemon);
    let mut holders = Holders::default();
    let holder = holders.spawn();
    let created = ok(
        &daemon,
        &[
            "ws",
            "provider",
            "create",
            "--repo",
            &repo.id,
            "--lease",
            HELD_LEASE,
            "--hold-while",
            &holder.to_string(),
        ],
    )
    .await;
    let id = text(&created["workspace_id"]);
    let follower = created["holder"]["follower_pid"].as_i64().unwrap();
    wait_record(&daemon, &id).await;
    std::fs::write(
        Path::new(&text(&created["path"])).join("held.txt"),
        "kept\n",
    )
    .unwrap();

    holders.kill(holder);
    until(Duration::from_secs(3), "the follower to exit", || {
        !running(follower)
    })
    .await;
    assert!(record(&daemon, &id).is_none());
    // Length, grace, a tick, and room for a slow machine.
    let reclaimed = until_state(&daemon, &id, "reclaimed", Duration::from_secs(30)).await;
    let commit = text(&reclaimed["commit_id"]);
    let read = ok(
        &daemon,
        &[
            "file", "read", "--repo", &repo.id, "-r", &commit, "held.txt",
        ],
    )
    .await;
    assert_eq!(read["content"], "kept\n", "{read}");
}

// 8
#[tokio::test(flavor = "multi_thread")]
async fn attach_after_restart() {
    let (daemon, repo) = daemon().await;
    let _followers = Followers::of(&daemon);
    let mut holders = Holders::default();
    let first = holders.spawn();
    let created = ok(
        &daemon,
        &[
            "ws",
            "provider",
            "create",
            "--repo",
            &repo.id,
            "--lease",
            HELD_LEASE,
            "--hold-while",
            &first.to_string(),
        ],
    )
    .await;
    let id = text(&created["workspace_id"]);
    let path = text(&created["path"]);
    let old_follower = created["holder"]["follower_pid"].as_i64().unwrap();
    wait_record(&daemon, &id).await;
    holders.kill(first);
    until(Duration::from_secs(3), "the first follower to exit", || {
        !running(old_follower)
    })
    .await;

    // Within the lease, a new holder takes it over and keeps it past the
    // first lease's end.
    let second = holders.spawn();
    let attached = ok(
        &daemon,
        &[
            "ws",
            "provider",
            "attach",
            "--workspace",
            &path,
            "--hold-while",
            &second.to_string(),
        ],
    )
    .await;
    assert_eq!(
        attached["workspace_id"], created["workspace_id"],
        "{attached}"
    );
    assert_eq!(attached["attached"], true);
    assert_eq!(attached["holder"]["pid"], second);
    // Past the first lease (15 s) and its grace (2 s).
    tokio::time::sleep(Duration::from_secs(18)).await;
    assert_eq!(inspect(&daemon, &id).await["state"], "active");

    // From stdin, the same holder: the follower is kept.
    let mut command = reef(&daemon);
    command
        .args([
            "-o",
            "json",
            "ws",
            "provider",
            "attach",
            "--stdin",
            "--hold-while",
        ])
        .arg(second.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    let mut child = command.spawn().unwrap();
    std::io::Write::write_all(
        child.stdin.as_mut().unwrap(),
        json!({"workspace": id}).to_string().as_bytes(),
    )
    .unwrap();
    drop(child.stdin.take());
    let output = tokio::task::spawn_blocking(move || child.wait_with_output().unwrap())
        .await
        .unwrap();
    assert!(output.status.success());
    let from_stdin: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        from_stdin["holder"]["follower_pid"],
        attached["holder"]["follower_pid"]
    );

    ok(&daemon, &["ws", "provider", "release", "--workspace", &id]).await;
}

// 8, continued
#[tokio::test(flavor = "multi_thread")]
async fn attach_refusals() {
    let (daemon, repo) = daemon().await;
    let _followers = Followers::of(&daemon);
    let created = ok(
        &daemon,
        &[
            "ws", "provider", "create", "--repo", &repo.id, "--lease", "60s",
        ],
    )
    .await;
    let id = text(&created["workspace_id"]);
    // Work, so the change outlives the release: an empty one is dropped.
    std::fs::write(
        Path::new(&text(&created["path"])).join("work.txt"),
        "work\n",
    )
    .unwrap();
    // Released: refused, with a `next` that starts again on its change.
    ok(&daemon, &["ws", "provider", "release", "--workspace", &id]).await;
    let error = fails(
        &daemon,
        &["ws", "provider", "attach", "--workspace", &id],
        5,
    )
    .await;
    let next: Vec<String> = serde_json::from_value(error["next"].clone()).unwrap();
    assert_eq!(next[..4], ["reef", "ws", "create", "--repo"], "{error}");
    let words: Vec<&str> = next[1..].iter().map(String::as_str).collect();
    let again = ok(&daemon, &words).await;
    ok(&daemon, &["ws", "release", &text(&again["id"])]).await;

    // An empty change is dropped with its workspace: start afresh.
    let empty = ok(
        &daemon,
        &[
            "ws", "provider", "create", "--repo", &repo.id, "--lease", "60s",
        ],
    )
    .await;
    let empty_id = text(&empty["workspace_id"]);
    ok(
        &daemon,
        &["ws", "provider", "release", "--workspace", &empty_id],
    )
    .await;
    let error = fails(
        &daemon,
        &["ws", "provider", "attach", "--workspace", &empty_id],
        5,
    )
    .await;
    let next: Vec<String> = serde_json::from_value(error["next"].clone()).unwrap();
    assert_eq!(
        next,
        ["reef", "ws", "create", "--repo", repo.id.as_str()],
        "{error}"
    );
    assert!(text(&error["hint"]).contains("empty"), "{error}");

    // Another owner's: refused, naming --owner.
    let theirs = ok(
        &daemon,
        &[
            "ws",
            "create",
            "--repo",
            &repo.id,
            "--owner",
            "someone@elsewhere",
        ],
    )
    .await;
    let error = fails(
        &daemon,
        &[
            "ws",
            "provider",
            "attach",
            "--workspace",
            &text(&theirs["id"]),
        ],
        5,
    )
    .await;
    assert!(text(&error["message"]).contains("--owner"), "{error}");
}

// 9
#[tokio::test(flavor = "multi_thread")]
async fn nested_create_starts_on_the_parent() {
    let (daemon, repo) = daemon().await;
    let _followers = Followers::of(&daemon);
    let outer = ok(
        &daemon,
        &[
            "ws", "provider", "create", "--repo", &repo.id, "--lease", "60s",
        ],
    )
    .await;
    let outer_path = PathBuf::from(text(&outer["path"]));
    std::fs::write(outer_path.join("nested.txt"), "from the parent\n").unwrap();
    let inner = ok(
        &daemon,
        &[
            "ws",
            "provider",
            "create",
            "--repo",
            &outer_path.display().to_string(),
            "--lease",
            "60s",
        ],
    )
    .await;
    assert_ne!(inner["workspace_id"], outer["workspace_id"]);
    let inner_path = PathBuf::from(text(&inner["path"]));
    assert_eq!(
        std::fs::read_to_string(inner_path.join("nested.txt")).unwrap(),
        "from the parent\n"
    );
    let outer_now = inspect(&daemon, &text(&outer["workspace_id"])).await;
    let shown = ok(
        &daemon,
        &["show", "--workspace", &text(&inner["workspace_id"])],
    )
    .await;
    assert!(
        shown.to_string().contains(&text(&outer_now["commit_id"])),
        "the inner change's parent is the outer's commit: {shown}"
    );
}

// 10
#[tokio::test(flavor = "multi_thread")]
async fn errors_are_documents() {
    let (daemon, repo) = daemon().await;
    let _followers = Followers::of(&daemon);
    let count = |list: &Value| list.as_array().map_or(0, Vec::len);
    let before = count(&ok(&daemon, &["ws", "list", "--all"]).await);

    let nowhere = tempfile::tempdir().unwrap();
    let error = fails(
        &daemon,
        &[
            "ws",
            "provider",
            "create",
            "--repo",
            &nowhere.path().display().to_string(),
        ],
        3,
    )
    .await;
    assert!(
        error["kind"].is_string() && error["message"].is_string(),
        "{error}"
    );

    let error = fails(
        &daemon,
        &[
            "ws",
            "provider",
            "create",
            "--repo",
            &repo.id,
            "--lease",
            HELD_LEASE,
            "--hold-while",
            "999999",
        ],
        2,
    )
    .await;
    assert_eq!(error["reason"], "HOLDER_NOT_RUNNING", "{error}");
    assert_eq!(error["metadata"]["field"], "hold_while");

    let error = fails(&daemon, &["ws", "provider", "attach", "--stdin"], 2).await;
    assert_eq!(error["reason"], "PROVIDER_INPUT_INVALID", "{error}");

    let error = fails(&daemon, &["ws", "provider", "attach"], 2).await;
    assert_eq!(error["metadata"]["field"], "workspace", "{error}");

    // Local only: a remote daemon's directories are not this machine's.
    let error = fails(
        &daemon,
        &["--remote", "elsewhere", "ws", "provider", "create"],
        9,
    )
    .await;
    assert!(text(&error["message"]).contains("ws provider"), "{error}");

    // A follower that cannot start: the workspace just made is released.
    // File modes do not stop root, so only another user can check it.
    if nix::unistd::geteuid().is_root() {
        return;
    }
    let logs = daemon.state_dir().join("logs");
    std::fs::create_dir_all(&logs).unwrap();
    let mode = |mode| {
        std::fs::set_permissions(&logs, std::os::unix::fs::PermissionsExt::from_mode(mode))
            .unwrap();
    };
    mode(0o500);
    let mut holders = Holders::default();
    let holder = holders.spawn().to_string();
    let output = run(
        &daemon,
        &[
            "-o",
            "json",
            "ws",
            "provider",
            "create",
            "--repo",
            &repo.id,
            "--hold-while",
            &holder,
        ],
    )
    .await;
    mode(0o700);
    assert_eq!(output.status.code(), Some(8), "{output:?}");
    common::schema::check(&["-o", "json", "ws", "provider", "create"], &output);
    // Released, or on its way: nothing is left active.
    let listed = ok(&daemon, &["ws", "list"]).await;
    let active = listed
        .as_array()
        .unwrap()
        .iter()
        .filter(|ws| ws["state"] == "active")
        .count();
    assert_eq!(active, 0, "{listed}");
    assert_eq!(
        count(&ok(&daemon, &["ws", "list", "--all"]).await),
        before + 1
    );
}

// 11
#[tokio::test(flavor = "multi_thread")]
async fn here_respects_the_holder() {
    let (daemon, repo) = daemon().await;
    // A loaded host can fail to watch a workspace (#575).
    daemon.handle.state().manager.scheduler().refuse_watches();
    let _followers = Followers::of(&daemon);
    let mut holders = Holders::default();
    let holder = holders.spawn();
    let held = ok(
        &daemon,
        &[
            "ws",
            "provider",
            "create",
            "--repo",
            &repo.id,
            "--lease",
            HELD_LEASE,
            "--hold-while",
            &holder.to_string(),
        ],
    )
    .await;
    let id = text(&held["workspace_id"]);
    wait_record(&daemon, &id).await;
    let here = |dir: String| {
        let mut command = reef(&daemon);
        command.current_dir(dir).args(["-o", "json", "here"]);
        finish(command)
    };
    let inside: Value = serde_json::from_slice(&here(text(&held["path"])).await.stdout).unwrap();
    assert_eq!(inside["held"], true, "{inside}");
    assert_eq!(inside["attention"], "watch-failed", "{inside}");
    assert_eq!(inside["next"], json!([]), "{inside}");
    let hint = text(&inside["hint"]);
    assert!(hint.contains("program that created"), "{inside}");
    assert!(
        hint.contains("`reef ws snapshot` records it now"),
        "{inside}"
    );

    // The holder gone, its follower gone: the record is stale, and not
    // held any more.
    let follower = held["holder"]["follower_pid"].as_i64().unwrap();
    holders.kill(holder);
    until(Duration::from_secs(4), "the follower to exit", || {
        !running(follower)
    })
    .await;
    let stale: Value = serde_json::from_slice(&here(text(&held["path"])).await.stdout).unwrap();
    assert_eq!(stale["held"], false, "{stale}");

    let free = ok(
        &daemon,
        &[
            "ws", "provider", "create", "--repo", &repo.id, "--lease", "1m",
        ],
    )
    .await;
    let outside: Value = serde_json::from_slice(&here(text(&free["path"])).await.stdout).unwrap();
    assert_eq!(outside["held"], false, "{outside}");
    assert_eq!(outside["attention"], "watch-failed", "{outside}");
    assert_eq!(
        outside["next"],
        json!(["reef", "ws", "release", text(&free["workspace_id"])]),
        "{outside}"
    );
}

// 12
#[tokio::test(flavor = "multi_thread")]
async fn renew_follow() {
    let (daemon, repo) = daemon().await;
    let _followers = Followers::of(&daemon);
    let created = ok(
        &daemon,
        &[
            "ws",
            "create",
            "--repo",
            &repo.id,
            "--lease",
            "60s",
            "--hold-while",
            "none",
        ],
    )
    .await;
    let id = text(&created["id"]);
    let follow = |pid: Option<i32>| {
        let mut command = reef(&daemon);
        command.args(["ws", "renew", "--follow"]);
        if let Some(pid) = pid {
            command.args(["--while-pid", &pid.to_string()]);
        }
        command
            .arg(&id)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let exits = |child: Child, within: Duration| async move {
        let deadline = Instant::now() + within;
        let mut child = child;
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                let output = child.wait_with_output().unwrap();
                return (status, output.stdout);
            }
            assert!(Instant::now() < deadline, "the follower did not exit");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };

    // The holder exits: so does the follower, with nothing on stdout.
    let mut holders = Holders::default();
    let holder = holders.spawn();
    let child = follow(Some(holder));
    wait_record(&daemon, &id).await;
    holders.kill(holder);
    let (status, stdout) = exits(child, Duration::from_secs(4)).await;
    assert!(status.success() && stdout.is_empty(), "{status:?}");
    assert!(record(&daemon, &id).is_none());

    // SIGTERM.
    let holder = holders.spawn();
    let child = follow(Some(holder));
    wait_record(&daemon, &id).await;
    kill(
        Pid::from_raw(i32::try_from(child.id()).unwrap()),
        Signal::SIGTERM,
    )
    .unwrap();
    let (status, _) = exits(child, Duration::from_secs(4)).await;
    assert!(status.success(), "{status:?}");

    // No holder: until the workspace is released.
    let child = follow(None);
    wait_record(&daemon, &id).await;
    ok(&daemon, &["ws", "release", &id]).await;
    let (status, _) = exits(child, Duration::from_secs(5)).await;
    assert!(status.success(), "{status:?}");

    // --while-pid needs --follow.
    let output = run(&daemon, &["ws", "renew", "--while-pid", "1", &id]).await;
    assert_eq!(output.status.code(), Some(2));
}

/// The contract document, and the commands' help, name no harness: an
/// adapter is where a harness is named (R2.26, the agent-agnostic rule).
#[test]
fn the_contract_names_no_harness() {
    let doc = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/workspace-provider.md"),
    )
    .unwrap();
    let mut texts = vec![doc];
    for words in [
        &["ws", "provider", "--help"][..],
        &["ws", "provider", "create", "--help"],
        &["ws", "provider", "attach", "--help"],
        &["ws", "provider", "release", "--help"],
        &["ws", "renew", "--help"],
    ] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_reef"))
            .args(words)
            .output()
            .unwrap();
        assert!(output.status.success(), "{words:?}");
        texts.push(String::from_utf8(output.stdout).unwrap());
    }
    for text in texts {
        let lower = text.to_lowercase();
        for harness in [
            "claude",
            "codex",
            "cursor",
            "opencode",
            "gemini",
            "anthropic",
            "openai",
            "gpt",
            "worktreecreate",
        ] {
            assert!(!lower.contains(harness), "{harness}: {text}");
        }
    }
}

/// Stands in for a coding-agent harness (R2.26 test 13) when
/// `REEF_FAKE_HARNESS` holds `{out, cwd, event, command}`: runs the hook
/// command with `sh -c`, the event on stdin and `cwd` as its directory, as
/// a harness runs a command hook; writes its stdout, stderr and exit code
/// under `out` (the code last); then stays alive, as the harness's own
/// process does, until killed. This test binary is not a shell, so
/// `--hold-while parent` resolves to it. Without the variable it does
/// nothing.
#[test]
fn fake_harness() {
    let Ok(spec) = std::env::var("REEF_FAKE_HARNESS") else {
        return;
    };
    let spec: Value = serde_json::from_str(&spec).unwrap();
    let out = PathBuf::from(text(&spec["out"]));
    let output = std::process::Command::new("sh")
        .arg("-c")
        .arg(text(&spec["command"]))
        .current_dir(text(&spec["cwd"]))
        .stdin(std::fs::File::open(text(&spec["event"])).unwrap())
        .output()
        .unwrap();
    std::fs::write(out.join("stdout"), &output.stdout).unwrap();
    std::fs::write(out.join("stderr"), &output.stderr).unwrap();
    // Written aside and renamed, so a reader never sees it half written.
    std::fs::write(
        out.join("code.partial"),
        output.status.code().unwrap_or(-1).to_string(),
    )
    .unwrap();
    std::fs::rename(out.join("code.partial"), out.join("code")).unwrap();
    loop {
        std::thread::sleep(Duration::from_secs(60));
    }
}

/// One hook run by a [`fake_harness`].
struct Hook {
    harness: Child,
    out: tempfile::TempDir,
}

impl Hook {
    /// Runs `command` on `event` (a fixture with `fields` replaced) in
    /// `cwd`, with `reef` on `PATH` unless `with_reef` is false.
    fn run(
        daemon: &TestDaemon,
        command: &str,
        fixture: &str,
        fields: &Value,
        cwd: &Path,
        with_reef: bool,
    ) -> Self {
        let out = tempfile::tempdir().unwrap();
        let mut event: Value = serde_json::from_str(
            &std::fs::read_to_string(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/hooks")
                    .join(fixture),
            )
            .unwrap(),
        )
        .unwrap();
        for (key, value) in fields.as_object().unwrap() {
            event[key] = value.clone();
        }
        let event_path = out.path().join("event.json");
        std::fs::write(&event_path, event.to_string()).unwrap();
        let bin = Path::new(env!("CARGO_BIN_EXE_reef"))
            .parent()
            .unwrap()
            .to_owned();
        let path = if with_reef {
            format!("{}:/usr/bin:/bin", bin.display())
        } else {
            "/usr/bin:/bin".to_owned()
        };
        let spec = json!({
            "out": out.path(),
            "cwd": cwd,
            "event": event_path,
            "command": command,
        });
        let mut harness = std::process::Command::new(std::env::current_exe().unwrap());
        for var in [
            "REEF_SOCKET",
            "REEF_CONFIG",
            "REEF_AGENT",
            "REEF_MODEL",
            "REEF_TASK",
            "AI_AGENT",
            "CLAUDECODE",
            "CLAUDE_CODE_SESSION_ID",
            "REEF_WORKSPACE",
            "REEF_REMOTE",
            "REEF_OUTPUT",
        ] {
            harness.env_remove(var);
        }
        let harness = harness
            .args(["--exact", "fake_harness", "--nocapture", "--test-threads=1"])
            .env("REEF_FAKE_HARNESS", spec.to_string())
            .env("REEF_STATE_DIR", daemon.state_dir())
            .env("PATH", path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Self { harness, out }
    }

    fn pid(&self) -> i64 {
        i64::from(self.harness.id())
    }

    /// The hook's exit code and stdout, once it has run.
    async fn done(&self) -> (i32, String) {
        let code = self.out.path().join("code");
        until(Duration::from_secs(60), "the hook to finish", || {
            code.exists()
        })
        .await;
        let read = |name: &str| std::fs::read_to_string(self.out.path().join(name)).unwrap();
        (read("code").trim().parse().unwrap(), read("stdout"))
    }
}

impl Drop for Hook {
    fn drop(&mut self) {
        let _ = self.harness.kill();
        let _ = self.harness.wait();
    }
}

/// The plugin's hook command for `event`.
fn hook_command(hooks: &Value, event: &str) -> String {
    text(&hooks["hooks"][event][0]["hooks"][0]["command"])
}

// 13
#[tokio::test(flavor = "multi_thread")]
#[expect(
    clippy::too_many_lines,
    reason = "one session's story, in the order the harness tells it"
)]
async fn adapter_drives_the_contract() {
    let (daemon, repo) = TestDaemon::with_synthetic_repo_and(Preset::Small, |config| {
        short_leases(config);
        config.file.lease.default = Duration::from_secs(15);
    })
    .await;
    let _followers = Followers::of(&daemon);
    let hooks: Value = serde_json::from_str(
        &std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../plugins/claude-code-workspaces/hooks/hooks.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let create = hook_command(&hooks, "WorktreeCreate");
    let remove = hook_command(&hooks, "WorktreeRemove");
    let rehold = hook_command(&hooks, "UserPromptSubmit");
    let root = repo.root.clone();
    let event = |pairs: Value| pairs;

    // WorktreeCreate: the path alone, on the last line, outside the
    // repository, normalized; held by the harness.
    let first = Hook::run(
        &daemon,
        &create,
        "claude-code-worktree-create.json",
        &event(json!({"cwd": root, "name": "r226-e2e"})),
        &root,
        true,
    );
    let (code, stdout) = first.done().await;
    assert_eq!(code, 0, "{stdout}");
    let lines: Vec<&str> = stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    assert_eq!(lines.len(), 1, "{stdout}");
    let path = PathBuf::from(lines[0]);
    assert!(path.is_absolute() && path.is_dir(), "{path:?}");
    assert!(!path.starts_with(&root), "{path:?}");
    assert!(
        path.components().all(|part| !matches!(
            part,
            std::path::Component::CurDir | std::path::Component::ParentDir
        )),
        "{path:?}"
    );
    let ws = ok(
        &daemon,
        &[
            "ws",
            "inspect",
            "--no-snapshot",
            &path.display().to_string(),
        ],
    )
    .await;
    let id = text(&ws["id"]);
    wait_record(&daemon, &id).await;
    assert_eq!(record(&daemon, &id).unwrap()["holder"]["pid"], first.pid());
    std::fs::write(path.join("hooked.txt"), "from the session\n").unwrap();

    // The session ends; a resumed one's first prompt, in the old
    // directory, holds it again, printing nothing.
    drop(first);
    let second = Hook::run(
        &daemon,
        &rehold,
        "claude-code-user-prompt-submit.json",
        &event(json!({"cwd": path})),
        &path,
        true,
    );
    let (code, stdout) = second.done().await;
    assert_eq!((code, stdout.as_str()), (0, ""));
    until(RECORD_WITHIN, "the second holder", || {
        record(&daemon, &id).is_some_and(|record| record["holder"]["pid"] == second.pid())
    })
    .await;

    // A prompt outside any workspace: nothing, and no failure.
    let elsewhere = tempfile::tempdir().unwrap();
    let outside = Hook::run(
        &daemon,
        &rehold,
        "claude-code-user-prompt-submit.json",
        &event(json!({"cwd": elsewhere.path()})),
        elsewhere.path(),
        true,
    );
    assert_eq!(outside.done().await, (0, String::new()));

    // The same name again: the same directory.
    let again = Hook::run(
        &daemon,
        &create,
        "claude-code-worktree-create.json",
        &event(json!({"cwd": root, "name": "r226-e2e"})),
        &root,
        true,
    );
    let (code, stdout) = again.done().await;
    assert_eq!((code, stdout.trim()), (0, path.to_str().unwrap()));

    // WorktreeRemove from a session that does not hold it, while two
    // sessions do: kept for them.
    let early = Hook::run(
        &daemon,
        &remove,
        "claude-code-worktree-remove.json",
        &event(json!({"worktree_path": path})),
        &root,
        true,
    );
    assert_eq!(early.done().await.0, 0);
    assert_eq!(inspect(&daemon, &id).await["state"], "active");

    // Both sessions end; their followers go.
    drop(second);
    drop(again);
    until(RECORD_WITHIN, "the followers to exit", || {
        record(&daemon, &id).is_none()
    })
    .await;

    // WorktreeRemove: released, the file in its final snapshot.
    let removed = Hook::run(
        &daemon,
        &remove,
        "claude-code-worktree-remove.json",
        &event(json!({"worktree_path": path})),
        &root,
        true,
    );
    assert_eq!(removed.done().await.0, 0);
    let released = inspect(&daemon, &id).await;
    assert_eq!(released["state"], "released", "{released}");
    let read = ok(
        &daemon,
        &[
            "file",
            "read",
            "--repo",
            &repo.id,
            "-r",
            &text(&released["commit_id"]),
            "hooked.txt",
        ],
    )
    .await;
    assert_eq!(read["content"], "from the session\n", "{read}");

    // No reef: the create fails, and the harness reports it.
    let missing = Hook::run(
        &daemon,
        &create,
        "claude-code-worktree-create.json",
        &event(json!({"cwd": root, "name": "r226-no-reef"})),
        &root,
        false,
    );
    assert_ne!(missing.done().await.0, 0);
}

/// A workspace with two holders is kept while either runs: a release for
/// one lets that one go, and the last release releases it.
#[tokio::test(flavor = "multi_thread")]
async fn two_holders_share_a_workspace() {
    let (daemon, repo) = daemon().await;
    let _followers = Followers::of(&daemon);
    let mut holders = Holders::default();
    let (a, b) = (holders.spawn(), holders.spawn());
    let create = |pid: i32| {
        let pid = pid.to_string();
        let daemon = &daemon;
        let repo_id = repo.id.clone();
        async move {
            ok(
                daemon,
                &[
                    "ws",
                    "provider",
                    "create",
                    "--repo",
                    &repo_id,
                    "--name",
                    "shared",
                    "--lease",
                    HELD_LEASE,
                    "--hold-while",
                    &pid,
                ],
            )
            .await
        }
    };
    let first = create(a).await;
    let second = create(b).await;
    assert_eq!(second["workspace_id"], first["workspace_id"]);
    assert_eq!(second["attached"], true);
    assert_ne!(
        second["holder"]["follower_pid"],
        first["holder"]["follower_pid"]
    );
    let id = text(&first["workspace_id"]);
    let followers = [
        first["holder"]["follower_pid"].as_i64().unwrap(),
        second["holder"]["follower_pid"].as_i64().unwrap(),
    ];
    // Each follower's own record, written after its first renewal.
    let holders_dir = daemon.state_dir().join("holders");
    until(RECORD_WITHIN, "both records", || {
        followers
            .iter()
            .all(|pid| holders_dir.join(format!("{id}.{pid}.json")).exists())
    })
    .await;
    // Each follower writes its own log: B's start leaves A's.
    let both = logs(&daemon, &id);
    assert_eq!(both.len(), 2, "{both:?}");

    // For B: B's follower stops, A keeps it.
    let kept = ok(
        &daemon,
        &[
            "ws",
            "provider",
            "release",
            "--workspace",
            &id,
            "--hold-while",
            &b.to_string(),
        ],
    )
    .await;
    assert_eq!(kept["released"], false, "{kept}");
    assert_eq!(kept["held_by"], 1);
    until(Duration::from_secs(3), "B's follower to exit", || {
        !running(followers[1])
    })
    .await;
    assert!(running(followers[0]));
    until(RECORD_WITHIN, "B's follower removes its log", || {
        logs(&daemon, &id).len() == 1
    })
    .await;
    let kept_log = logs(&daemon, &id);
    assert!(
        kept_log[0].ends_with(format!("follower-{id}-{}.log", followers[0])),
        "{kept_log:?}"
    );
    assert_eq!(inspect(&daemon, &id).await["state"], "active");

    // For A, the last: released.
    let released = ok(
        &daemon,
        &[
            "ws",
            "provider",
            "release",
            "--workspace",
            &id,
            "--hold-while",
            &a.to_string(),
        ],
    )
    .await;
    assert_eq!(released["released"], true, "{released}");
    until(Duration::from_secs(3), "A's follower to exit", || {
        !running(followers[0])
    })
    .await;
}

/// A name used again after its workspace ended starts on the change it
/// left, when that was kept; any other name, on the default start.
#[tokio::test(flavor = "multi_thread")]
async fn a_name_starts_again_on_its_kept_change() {
    let (daemon, repo) = daemon().await;
    let _followers = Followers::of(&daemon);
    let create = [
        "ws", "provider", "create", "--repo", &repo.id, "--name", "again", "--lease", "60s",
    ];
    let first = ok(&daemon, &create).await;
    std::fs::write(
        Path::new(&text(&first["path"])).join("left.txt"),
        "left here\n",
    )
    .unwrap();
    ok(
        &daemon,
        &[
            "ws",
            "provider",
            "release",
            "--workspace",
            &text(&first["workspace_id"]),
        ],
    )
    .await;
    let second = ok(&daemon, &create).await;
    assert_ne!(second["workspace_id"], first["workspace_id"]);
    assert_eq!(second["attached"], false);
    assert_eq!(
        std::fs::read_to_string(Path::new(&text(&second["path"])).join("left.txt")).unwrap(),
        "left here\n"
    );
    let other = ok(
        &daemon,
        &[
            "ws", "provider", "create", "--repo", &repo.id, "--name", "fresh", "--lease", "60s",
        ],
    )
    .await;
    assert!(!Path::new(&text(&other["path"])).join("left.txt").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn create_is_held_while_its_caller_runs() {
    let (daemon, repo) = daemon().await;
    // A loaded host can fail to watch the workspace (#570); the hold must
    // not depend on the watcher.
    daemon.handle.state().manager.scheduler().refuse_watches();
    let _followers = Followers::of(&daemon);
    let root = repo.root.clone();
    let mut agent = Hook::run(
        &daemon,
        &format!(
            "reef --no-autostart -o json ws create --repo {} --lease {HELD_LEASE}",
            repo.id
        ),
        "claude-code-user-prompt-submit.json",
        &json!({}),
        &root,
        true,
    );
    let (code, stdout) = agent.done().await;
    assert_eq!(code, 0, "{stdout}");
    let created: Value = serde_json::from_str(&stdout).unwrap();
    let id = text(&created["id"]);

    tokio::time::sleep(Duration::from_secs(20)).await;
    let held = inspect(&daemon, &id).await;
    assert_eq!(held["state"], "active", "{held}");
    let mut here = reef(&daemon);
    here.current_dir(text(&created["path"]))
        .args(["-o", "json", "here"]);
    let inside: Value = serde_json::from_slice(&finish(here).await.stdout).unwrap();
    assert_eq!(inside["held"], false, "{inside}");

    let _ = agent.harness.kill();
    let _ = agent.harness.wait();
    until_state(&daemon, &id, "reclaimed", Duration::from_secs(40)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn create_is_held_while_a_named_process_runs() {
    let (daemon, repo) = daemon().await;
    let _followers = Followers::of(&daemon);
    let mut holders = Holders::default();
    let holder = holders.spawn();
    let created = ok(
        &daemon,
        &[
            "ws",
            "create",
            "--repo",
            &repo.id,
            "--lease",
            HELD_LEASE,
            "--hold-while",
            &holder.to_string(),
        ],
    )
    .await;
    let id = text(&created["id"]);
    wait_record(&daemon, &id).await;
    assert_eq!(record(&daemon, &id).unwrap()["holder"]["pid"], holder);

    tokio::time::sleep(Duration::from_secs(20)).await;
    let held = inspect(&daemon, &id).await;
    assert_eq!(held["state"], "active", "{held}");
    assert_eq!(logs(&daemon, &id).len(), 1);

    holders.kill(holder);
    until(RECORD_WITHIN, "the follower removes its log", || {
        logs(&daemon, &id).is_empty()
    })
    .await;
    until_state(&daemon, &id, "reclaimed", Duration::from_secs(40)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn gc_removes_the_logs_of_ended_workspaces() {
    let (daemon, repo) = daemon().await;
    let _followers = Followers::of(&daemon);
    let mut holders = Holders::default();
    let holder = holders.spawn().to_string();
    let create = [
        "ws",
        "create",
        "--repo",
        &repo.id,
        "--lease",
        HELD_LEASE,
        "--hold-while",
        &holder,
    ];
    let ended = text(&ok(&daemon, &create).await["id"]);
    let held = text(&ok(&daemon, &create).await["id"]);
    let lost = text(&ok(&daemon, &create).await["id"]);
    wait_record(&daemon, &ended).await;
    wait_record(&daemon, &held).await;
    wait_record(&daemon, &lost).await;
    ok(&daemon, &["ws", "release", &lost]).await;
    until(
        RECORD_WITHIN,
        "the released workspace's follower ends",
        || record(&daemon, &lost).is_none(),
    )
    .await;
    let said = said(&daemon, &lost);
    assert!(said.contains("cannot be renewed"), "{said:?}");
    let follower = record(&daemon, &ended).unwrap()["follower"]["pid"]
        .as_i64()
        .unwrap();
    kill(
        Pid::from_raw(i32::try_from(follower).unwrap()),
        Signal::SIGKILL,
    )
    .unwrap();
    ok(&daemon, &["ws", "release", &ended]).await;
    assert_eq!(logs(&daemon, &ended).len(), 1);

    ok(&daemon, &["ws", "gc", "--dry-run", "--repo", &repo.id]).await;
    assert_eq!(logs(&daemon, &ended).len(), 1, "a dry run removed a log");
    ok(&daemon, &["ws", "gc", "--repo", &repo.id]).await;
    for id in [&ended, &lost] {
        assert!(
            logs(&daemon, id).is_empty(),
            "an ended workspace's log is kept"
        );
    }
    assert!(
        logs(&daemon, &held).len() == 1,
        "a held workspace's log is removed"
    );
}

/// A follower started through another daemon's socket, with this state
/// directory, writes its log here; this daemon's GC, which has no such
/// workspace, keeps the log while the follower runs.
#[tokio::test(flavor = "multi_thread")]
async fn gc_keeps_a_running_followers_log_of_another_daemon() {
    let (served, served_repo) = daemon().await;
    let (here, repo) = daemon().await;
    let _followers = Followers::of(&here);
    let mut holders = Holders::default();
    let holder = holders.spawn().to_string();
    let mut command = reef(&here);
    command
        .arg("--socket")
        .arg(served.handle.socket_path())
        .args(["-o", "json", "ws", "create", "--repo", &served_repo.id])
        .args(["--lease", HELD_LEASE, "--hold-while", &holder]);
    let output = finish(command).await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let created: Value = serde_json::from_slice(&output.stdout).unwrap();
    let id = text(&created["id"]);
    wait_record(&here, &id).await;
    assert_eq!(logs(&here, &id).len(), 1);

    ok(&here, &["ws", "gc", "--repo", &repo.id]).await;
    assert_eq!(
        logs(&here, &id).len(),
        1,
        "a running follower's log is removed"
    );

    let follower = record(&here, &id).unwrap()["follower"]["pid"]
        .as_i64()
        .unwrap();
    kill(
        Pid::from_raw(i32::try_from(follower).unwrap()),
        Signal::SIGKILL,
    )
    .unwrap();
    until(RECORD_WITHIN, "the killed follower is gone", || {
        !running(follower)
    })
    .await;
    ok(&here, &["ws", "gc", "--repo", &repo.id]).await;
    assert_eq!(
        logs(&here, &id),
        Vec::<PathBuf>::new(),
        "an exited follower's log is kept"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn create_held_by_none_is_reclaimed() {
    let (daemon, repo) = daemon().await;
    let _followers = Followers::of(&daemon);
    let created = ok(
        &daemon,
        &["ws", "create", "--repo", &repo.id, "--hold-while", "none"],
    )
    .await;
    let id = text(&created["id"]);
    assert!(logs(&daemon, &id).is_empty(), "a follower started");
    until_state(&daemon, &id, "reclaimed", Duration::from_secs(30)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn create_held_by_a_dead_process_creates_nothing() {
    let (daemon, repo) = daemon().await;
    let mut holders = Holders::default();
    let holder = holders.spawn();
    holders.kill(holder);
    let error = fails(
        &daemon,
        &[
            "ws",
            "create",
            "--repo",
            &repo.id,
            "--hold-while",
            &holder.to_string(),
        ],
        2,
    )
    .await;
    assert_eq!(error["reason"], "HOLDER_NOT_RUNNING", "{error}");
    let listed = ok(&daemon, &["ws", "list", "--repo", &repo.id]).await;
    assert_eq!(listed, json!([]), "{listed}");
}

#[tokio::test(flavor = "multi_thread")]
async fn create_without_a_follower_still_creates() {
    use std::os::unix::fs::PermissionsExt as _;

    let (daemon, repo) = daemon().await;
    let _followers = Followers::of(&daemon);
    let logs = daemon.state_dir().join("logs");
    std::fs::create_dir_all(&logs).unwrap();
    std::fs::set_permissions(&logs, std::fs::Permissions::from_mode(0o500)).unwrap();
    let mut holders = Holders::default();
    let holder = holders.spawn().to_string();
    let output = run(
        &daemon,
        &[
            "-o",
            "json",
            "ws",
            "create",
            "--repo",
            &repo.id,
            "--hold-while",
            &holder,
        ],
    )
    .await;
    std::fs::set_permissions(&logs, std::fs::Permissions::from_mode(0o700)).unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let created: Value = serde_json::from_slice(&output.stdout).unwrap();
    let id = text(&created["id"]);
    assert!(stderr.contains(&format!("reef ws renew {id}")), "{stderr}");
    assert_eq!(inspect(&daemon, &id).await["state"], "active");
    assert!(record(&daemon, &id).is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_creators_hold_does_not_keep_a_provider_release() {
    let (daemon, repo) = daemon().await;
    let _followers = Followers::of(&daemon);
    let mut holders = Holders::default();
    let creator = holders.spawn().to_string();
    let session = holders.spawn().to_string();
    let created = ok(
        &daemon,
        &[
            "ws",
            "create",
            "--repo",
            &repo.id,
            "--lease",
            HELD_LEASE,
            "--hold-while",
            &creator,
        ],
    )
    .await;
    let id = text(&created["id"]);
    wait_record(&daemon, &id).await;
    ok(
        &daemon,
        &[
            "ws",
            "provider",
            "attach",
            "--workspace",
            &id,
            "--hold-while",
            &session,
        ],
    )
    .await;
    let released = ok(
        &daemon,
        &[
            "ws",
            "provider",
            "release",
            "--workspace",
            &id,
            "--hold-while",
            &session,
        ],
    )
    .await;
    assert_eq!(released["released"], true, "{released}");
    assert_eq!(inspect(&daemon, &id).await["state"], "released");
}

/// A follower told a holder's start time does not follow another process
/// that has since taken the holder's pid.
#[tokio::test(flavor = "multi_thread")]
async fn a_follower_does_not_follow_a_reused_pid() {
    let (daemon, repo) = daemon().await;
    let _followers = Followers::of(&daemon);
    let created = ok(
        &daemon,
        &[
            "ws",
            "create",
            "--repo",
            &repo.id,
            "--lease",
            HELD_LEASE,
            "--hold-while",
            "none",
        ],
    )
    .await;
    let id = text(&created["id"]);
    let mut holders = Holders::default();
    let other = holders.spawn().to_string();
    let output = run(
        &daemon,
        &[
            "ws",
            "renew",
            "--follow",
            "--while-pid",
            &other,
            "--while-started-at",
            "1",
            &id,
        ],
    )
    .await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(record(&daemon, &id).is_none());
}

/// #279: a create whose lockfile has no store build goes on without the
/// store, marks the workspace `store-missing`, and says so on stderr with
/// the `reef store build` to run, as `ws create` does.
#[tokio::test(flavor = "multi_thread")]
async fn create_notes_a_missing_store() {
    let (daemon, repo) = daemon().await;
    let spec = "[[store]]\nname = \"deps\"\nlockfile = \"deps.lock\"\nmount = \"vendor/deps\"\nbuild = [\"true\"]\n";
    for (path, contents) in [("reef.toml", spec), ("deps.lock", "v1\n")] {
        std::fs::write(repo.root.join(path), contents).unwrap();
    }
    let root = repo.root.clone();
    tokio::task::spawn_blocking(move || {
        pollster::block_on(async {
            let settings = reef_daemon::testing::test_settings();
            let mut repo = reef_lib::jj::Repo::open(&root, &settings).await.unwrap();
            repo.snapshot("declare a store").await.unwrap();
        });
    })
    .await
    .unwrap();

    let output = run(
        &daemon,
        &["-o", "json", "ws", "provider", "create", "--repo", &repo.id],
    )
    .await;
    let note = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{note}");
    let created: Value = serde_json::from_slice(&output.stdout).unwrap();
    let id = text(&created["workspace_id"]);
    assert_eq!(inspect(&daemon, &id).await["attention"], "store-missing");
    assert!(
        note.contains("reef: No build of store deps")
            && note.contains(&format!("next: reef store build deps --repo {}", repo.id)),
        "{note}"
    );
}
