//! The `reef` CLI against a daemon (R1.22): output modes, exit codes,
//! autostart, and `daemon start|stop|status`. Tests 1 to 11 are the brief's;
//! R1.17 adds `ws_gc_dry_run`, R1.20 the store tests, R1.25 the implicit
//! registration tests, and R1.26 the agent contract tests at the end.
//!
//! Most tests run a [`TestDaemon`] in this process and the `reef` binary
//! against its socket with `--no-autostart`, so a mistake never starts a
//! second daemon. Stdout is piped, so JSON is the default output.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use assert_cmd::Command;
use assert_cmd::assert::OutputAssertExt as _;
use nix::errno::Errno;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use reef_api::v1::IfNotJj;
use reef_daemon::model::{Timestamp, WorkspaceState};
use reef_daemon::testing::{
    SyntheticRepo, TestDaemon, init_synthetic_repo, short_tmp, test_settings,
};
use reef_testing::synth::Preset;
use serde_json::Value;
use tempfile::TempDir;

mod common;

/// The variables a test's `reef` must not inherit.
const CLEARED_ENV: &[&str] = &[
    "REEF_SOCKET",
    "REEF_CONFIG",
    "REEF_LOG",
    "RUST_LOG",
    "REEF_LOG_FORMAT",
    "REEF_OUTPUT",
    "REEF_WORKSPACE",
    "REEF_AGENT",
    "REEF_MODEL",
    "REEF_TASK",
    "AI_AGENT",
    "CLAUDECODE",
    "CLAUDE_CODE_SESSION_ID",
    "CARGO_TARGET_DIR",
    "CARGO_BUILD_TARGET_DIR",
    "OPENCODE",
];

/// `reef` with a clean environment and the given state directory, and this
/// build's `reef-daemon` beside it for the commands that run it.
fn reef_in(state_dir: &Path) -> Command {
    common::daemon_bin();
    let mut command = Command::new(env!("CARGO_BIN_EXE_reef"));
    for var in CLEARED_ENV {
        command.env_remove(var);
    }
    command.env("REEF_STATE_DIR", state_dir);
    command.env("CARGO_HOME", empty_cargo_home());
    command
}

/// An empty directory for `CARGO_HOME`, so no test reads the user's
/// `~/.cargo/config.toml`.
fn empty_cargo_home() -> &'static Path {
    static DIR: OnceLock<TempDir> = OnceLock::new();
    DIR.get_or_init(|| tempfile::tempdir().unwrap()).path()
}

/// `reef --no-autostart` against `daemon`.
fn reef(daemon: &TestDaemon) -> Command {
    let mut command = reef_in(daemon.state_dir());
    command.arg("--no-autostart");
    command
}

/// Runs `command` with `args` off the runtime's worker threads, which the
/// in-process daemon needs, and checks its output against `reef schema`
/// (R2.24).
async fn run(mut command: Command, args: &[&str]) -> Output {
    command.args(args);
    let output = tokio::task::spawn_blocking(move || command.output().unwrap())
        .await
        .unwrap();
    common::schema::check(args, &output);
    output
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

/// Stdout as exactly one JSON value, after asserting success.
fn json(output: &Output) -> Value {
    assert!(output.status.success(), "{}", stderr(output));
    serde_json::from_str(&stdout(output)).unwrap_or_else(|e| panic!("{e}: {}", stdout(output)))
}

/// Asserts the exit code and that stdout is exactly one JSON error object
/// of `kind`. Returns stderr.
fn failed(output: &Output, code: i32, kind: &str) -> String {
    output.clone().assert().code(code);
    let value: Value = serde_json::from_str(&stdout(output))
        .unwrap_or_else(|e| panic!("{e}: {:?}", stdout(output)));
    assert_eq!(value["error"]["kind"], kind, "{value}");
    assert!(value["error"]["message"].is_string(), "{value}");
    let text = stderr(output);
    assert!(text.starts_with("error: "), "{text}");
    text
}

/// The arguments after `reef` in a command vector from `next`.
fn next_args(next: &Value) -> Vec<String> {
    next.as_array()
        .unwrap()
        .iter()
        .skip(1)
        .map(|arg| arg.as_str().unwrap().to_owned())
        .collect()
}

/// A command vector as arguments for `run`.
fn cmd_args(argv: &[String]) -> Vec<&str> {
    argv.iter().map(String::as_str).collect()
}

/// Whether a `reef here` answer is on an overlay backend. With
/// `REEF_TEST_EXPECT_OVERLAY` set (the overlayfs CI job), a workspace on
/// another backend fails the test instead of taking its non-overlay path.
fn is_overlay(here: &Value) -> bool {
    let backend = here["backend"].as_str().unwrap_or("<missing>");
    let overlay = matches!(backend, "overlayfs" | "fuse-overlayfs");
    if std::env::var_os("REEF_TEST_EXPECT_OVERLAY").is_some() {
        assert!(
            overlay,
            "REEF_TEST_EXPECT_OVERLAY is set, but the workspace backend is {backend}: {here}"
        );
    }
    overlay
}

/// Asserts the first `reef here` of a store-mismatch workspace names the
/// move and builds in `sentence`: on overlay `next` is the step's and the
/// warning sits in the hint; on other backends `next` is the move and the
/// hint starts with `sentence`.
fn assert_store_advice(first: &Value, sentence: &str) {
    let hint = first["hint"].as_str().unwrap();
    let id = first["id"].as_str().unwrap();
    if is_overlay(first) {
        assert_eq!(
            first["next"],
            serde_json::json!(["reef", "describe", "-m"]),
            "{first}"
        );
        assert!(
            hint.contains("the move also deletes ignored files"),
            "{hint}"
        );
        assert!(hint.contains(sentence), "{hint}");
    } else {
        assert_eq!(
            first["next"],
            serde_json::json!(["reef", "ws", "move", id, "--change", "@"]),
            "{first}"
        );
        assert!(hint.starts_with(sentence), "{hint}");
    }
}

/// Follows a `store-hash-mismatch` workspace's advice until it has no
/// mark, up to four rounds: runs `next` from `reef here`, and when a
/// command refuses, the command vector its error names. On an overlay
/// backend `next` is the step's, so it runs the move the hint names
/// instead. Returns the build commands followed, the last `reef here`, and
/// the rounds taken.
async fn follow_store_advice(daemon: &TestDaemon, path: &Path) -> (Vec<Value>, Value, usize) {
    let mut here = json(&run(reef_at(daemon, path), &["-o", "json", "here"]).await);
    let overlay = is_overlay(&here);
    let overlay_move = format!(
        "reef ws move {} --change @",
        here["id"].as_str().unwrap_or_default()
    );
    if overlay {
        let hint = here["hint"].as_str().unwrap();
        assert!(hint.contains(&format!("`{overlay_move}`")), "{here}");
        assert!(
            hint.contains("the move also deletes ignored files"),
            "{here}"
        );
        assert_ne!(
            here["next"],
            serde_json::json!([
                "reef",
                "ws",
                "move",
                here["id"].as_str().unwrap_or_default(),
                "--change",
                "@"
            ]),
            "{here}"
        );
    }
    let mut rounds = 0;
    let mut asked: Vec<Value> = Vec::new();
    while here["attention"] == "store-hash-mismatch" && rounds < 4 {
        let next: Vec<String> = if overlay {
            overlay_move.split(' ').skip(1).map(str::to_owned).collect()
        } else {
            next_args(&here["next"])
        };
        let output = run(reef(daemon), &cmd_args(&next)).await;
        if output.status.success() {
            json(&output);
        } else {
            failed(&output, 6, "unavailable");
            let error: Value = serde_json::from_str(&stdout(&output)).unwrap();
            let build_next = error["error"]["next"].clone();
            assert!(!build_next.is_null(), "{error}");
            asked.push(build_next.clone());
            let argv = next_args(&build_next);
            json(&run(reef(daemon), &cmd_args(&argv)).await);
        }
        rounds += 1;
        here = json(&run(reef_at(daemon, path), &["-o", "json", "here"]).await);
    }
    (asked, here, rounds)
}

async fn with_repo() -> (TestDaemon, SyntheticRepo) {
    TestDaemon::with_synthetic_repo(Preset::Small).await
}

/// The first entry of a directory, by name, that is not hidden and is a
/// directory if `dir` is set.
fn first_entry(root: &Path, dir: bool) -> PathBuf {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| !path.file_name().unwrap().to_str().unwrap().starts_with('.'))
        .filter(|path| path.is_dir() == dir)
        .collect();
    entries.sort();
    entries.into_iter().next().unwrap()
}

async fn create(daemon: &TestDaemon, repo: &SyntheticRepo) -> Value {
    json(&run(reef(daemon), &["ws", "create", "--repo", &repo.id]).await)
}

/// R1.28: `reef --version` names the commit and target, so a bug report
/// names the exact binary. The commit is `unknown` outside a git checkout
/// (a source tarball, a Reef workspace).
#[test]
fn version_names_commit_and_target() {
    let tmp = tempfile::tempdir().unwrap();
    let output = reef_in(tmp.path()).arg("--version").output().unwrap();
    assert!(output.status.success());
    let text = stdout(&output);
    let rest = text
        .trim_end()
        .strip_prefix(concat!("reef ", env!("CARGO_PKG_VERSION"), " ("))
        .and_then(|rest| rest.strip_suffix(')'))
        .unwrap_or_else(|| panic!("unexpected --version: {text}"));
    let (commit, target) = rest.split_once(", ").unwrap();
    assert!(
        commit == "unknown"
            || (commit.len() == 12 && commit.bytes().all(|byte| byte.is_ascii_hexdigit())),
        "{commit}"
    );
    assert!(target.starts_with(std::env::consts::ARCH), "{target}");
    assert!(target.contains(match std::env::consts::OS {
        "macos" => "apple-darwin",
        os => os,
    }));
}

// 1
#[test]
fn help_lists_every_command() {
    let tmp = tempfile::tempdir().unwrap();
    let output = reef_in(tmp.path()).arg("--help-all").output().unwrap();
    let text = stdout(&output);
    for command in [
        "ws",
        "here",
        "status",
        "log",
        "show",
        "diff",
        "describe",
        "abandon",
        "undo",
        "op",
        "file",
        "evidence",
        "identity",
        "provenance",
        "guide",
        "init",
        "mcp",
        "schema",
        "daemon",
        "config",
        "repo",
        "store",
        "backup",
        "restore",
        "completions",
        "comment",
    ] {
        assert!(
            text.lines()
                .any(|line| line.trim_start().starts_with(&format!("{command} "))),
            "{command}: {text}"
        );
    }
    let output = reef_in(tmp.path()).args(["ws", "--help"]).output().unwrap();
    let text = stdout(&output);
    for command in [
        "create", "list", "inspect", "snapshot", "release", "move", "run", "gc",
    ] {
        assert!(
            text.lines()
                .any(|line| line.trim_start().starts_with(&format!("{command} "))),
            "{command}: {text}"
        );
    }
}

// 2
#[tokio::test(flavor = "multi_thread")]
async fn brief_json_when_piped() {
    let (daemon, repo) = with_repo().await;
    let output = run(reef(&daemon), &["repo", "list"]).await;
    let value = json(&output);
    let list = value.as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["id"], repo.id.as_str());
    // A command without a view: its full JSON, compact (ADR 0045).
    assert_eq!(stdout(&output).lines().count(), 3, "{}", stdout(&output));
    assert!(list[0]["root"].is_string(), "{value}");

    // `ws list`: one compact element per line, with only the keys an agent
    // acts on.
    let created = create(&daemon, &repo).await;
    let output = run(reef(&daemon), &["ws", "list"]).await;
    let text = stdout(&output);
    assert_eq!(text.lines().collect::<Vec<_>>().len(), 3, "{text}");
    let listed = json(&output);
    let keys: Vec<&String> = listed[0].as_object().unwrap().keys().collect();
    assert_eq!(keys, ["changed_file_count", "id", "owner"], "{listed}");
    assert_eq!(listed[0]["id"], created["id"]);
    let full = run(reef(&daemon), &["-o", "json", "ws", "list"]).await;
    let full_value = json(&full);
    for key in ["path", "lease", "changed_file_count"] {
        assert!(full_value[0].get(key).is_some(), "{key}: {full_value}");
    }
    assert!(stdout(&full).contains("\n    \"path\": "), "pretty");
    // The same full JSON, but for what the watcher changes in between.
    let mut env = reef(&daemon);
    env.env("REEF_OUTPUT", "json");
    let steady = |mut value: Value| {
        for ws in value.as_array_mut().unwrap() {
            let ws = ws.as_object_mut().unwrap();
            for key in [
                "watch_state",
                "last_snapshot_at",
                "last_snapshot_op",
                "commit_id",
            ] {
                ws.remove(key);
            }
        }
        value
    };
    assert_eq!(
        steady(json(&run(env, &["ws", "list"]).await)),
        steady(full_value.clone())
    );
    let mut env = reef(&daemon);
    env.env("REEF_OUTPUT", "json");
    assert_eq!(
        stdout(&run(env, &["-o", "brief", "ws", "list"]).await),
        text
    );

    let output = run(reef(&daemon), &["-o", "text", "repo", "list"]).await;
    output.clone().assert().success();
    let text = stdout(&output);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2, "{text}");
    assert!(lines[0].starts_with("ID  "), "{text}");
    assert!(lines[0].contains("ROOT"), "{text}");
    assert!(lines[1].starts_with(&repo.id), "{text}");
}

// 3
#[tokio::test(flavor = "multi_thread")]
async fn repo_register_and_list() {
    let daemon = TestDaemon::start().await;
    let root = daemon.tmp.path().join("repo");
    let at = root.clone();
    tokio::task::spawn_blocking(move || init_synthetic_repo(&at, Preset::Small))
        .await
        .unwrap();
    let root = root.canonicalize().unwrap();

    let registered = json(&run(reef(&daemon), &["repo", "register", root.to_str().unwrap()]).await);
    let id = registered["id"].as_str().unwrap().to_owned();
    assert_eq!(id.len(), 16);
    assert_eq!(registered["root"], root.to_str().unwrap());
    assert_eq!(registered["colocated"], false);

    let listed = json(&run(reef(&daemon), &["repo", "list"]).await);
    assert_eq!(listed[0]["id"], id.as_str());
    assert_eq!(listed[0]["colocated"], false);

    // From inside the repository, by the default path `.`.
    let mut again = reef(&daemon);
    again.current_dir(first_entry(&root, true));
    let output = run(again, &["repo", "register"]).await;
    let answer = json(&output);
    assert_eq!(answer["id"], id.as_str());
    assert_eq!(answer["already_registered"], true, "{answer}");
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(said.contains("already registered"), "{said}");
}

// 4
#[tokio::test(flavor = "multi_thread")]
async fn ws_create_prints_path() {
    let (daemon, repo) = with_repo().await;
    let output = run(
        reef(&daemon),
        &["-o", "text", "ws", "create", "--repo", &repo.id],
    )
    .await;
    output.clone().assert().success();
    let text = stdout(&output);
    let path = text.strip_suffix('\n').unwrap();
    assert!(!path.contains('\n'), "{text:?}");
    assert!(Path::new(path).is_absolute(), "{text:?}");
    let file = first_entry(&repo.root, false);
    assert_eq!(
        std::fs::read(Path::new(path).join(file.file_name().unwrap())).unwrap(),
        std::fs::read(&file).unwrap()
    );

    // JSON, and the repository taken from the current directory.
    let mut from_root = reef(&daemon);
    from_root.current_dir(&repo.root);
    let value = json(&run(from_root, &["ws", "create", "--purpose", "cli test"]).await);
    assert_eq!(value["id"].as_str().unwrap().len(), 16);
    assert_eq!(value["repo_id"], repo.id.as_str());
    assert!(Path::new(value["path"].as_str().unwrap()).is_dir());
    assert_eq!(value["change_id"].as_str().unwrap().len(), 32);
    assert_eq!(value["purpose"], "cli test");
    assert!(
        value["owner"].as_str().unwrap().contains('@'),
        "the default owner is <user>@<host>: {value}"
    );
    let expires = value["lease"]["expires_at"].as_str().unwrap();
    assert!(expires.ends_with('Z'), "RFC 3339 UTC: {expires}");
}

// 5
#[tokio::test(flavor = "multi_thread")]
async fn ws_list_and_inspect() {
    let (daemon, repo) = with_repo().await;
    let created = create(&daemon, &repo).await;
    let id = created["id"].as_str().unwrap().to_owned();

    let listed = json(&run(reef(&daemon), &["-o", "json", "ws", "list"]).await);
    let listed = listed.as_array().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["state"], "active");

    let output = run(reef(&daemon), &["-o", "text", "ws", "list"]).await;
    let text = stdout(&output);
    let header = text.lines().next().unwrap();
    let columns: Vec<&str> = header.split_whitespace().collect();
    assert_eq!(
        columns,
        [
            "ID",
            "STATE",
            "CHANGE",
            "FILES",
            "DISK",
            "OWNER",
            "LEASE",
            "BACKEND",
            "ATTENTION",
            "PATH"
        ]
    );
    assert!(text.contains(" left "), "a relative lease: {text}");

    let inspected = json(&run(reef(&daemon), &["ws", "inspect", &id[..4]]).await);
    assert_eq!(inspected["id"], id.as_str());
    assert!(
        inspected["disk_usage"]["files_changed"].is_u64(),
        "{inspected}"
    );
    // R1.16: the snapshot index's counts and recent list.
    assert!(inspected["snapshot_count"].is_u64(), "{inspected}");
    assert!(inspected["local_snapshot_count"].is_u64(), "{inspected}");
    assert!(inspected["recent_snapshots"].is_array(), "{inspected}");
    let output = run(reef(&daemon), &["-o", "text", "ws", "inspect", &id]).await;
    assert!(stdout(&output).starts_with("id:"), "{}", stdout(&output));
    assert!(
        stdout(&output).contains("\nsnapshots:"),
        "{}",
        stdout(&output)
    );

    // A hex prefix nothing has: 3. Not hex at all: 2.
    let first = if id.starts_with('f') { '0' } else { 'f' };
    let missing = format!("{first}{}", &id[1..4]);
    failed(
        &run(reef(&daemon), &["ws", "inspect", &missing]).await,
        3,
        "not_found",
    );
    failed(
        &run(reef(&daemon), &["ws", "inspect", "zzzz"]).await,
        2,
        "invalid_argument",
    );

    // A second row sharing the first four characters: 2, naming both.
    let state = daemon.handle.state();
    let mut twin = state.db.workspace(id.parse().unwrap()).unwrap();
    let suffix = if &id[4..] == "000000000000" {
        "ffffffffffff"
    } else {
        "000000000000"
    };
    let twin_id = format!("{}{suffix}", &id[..4]);
    twin.id = twin_id.parse().unwrap();
    twin.path = PathBuf::from(format!("/nonexistent/{twin_id}"));
    twin.state_dir = PathBuf::from(format!("/nonexistent/{twin_id}.state"));
    twin.state = WorkspaceState::Released;
    twin.lease_id = None;
    state.db.insert_workspace(&twin).unwrap();
    let text = failed(
        &run(reef(&daemon), &["ws", "inspect", &id[..4]]).await,
        2,
        "invalid_argument",
    );
    assert!(text.contains("ambiguous"), "{text}");
    assert!(text.contains(&id) && text.contains(&twin_id), "{text}");
    // R1.26: a hint, and no command to run, since only the agent can pick.
    assert!(text.contains("\nhint: Give more of the id: "), "{text}");
    assert!(!text.contains("\nnext: "), "{text}");
}

// 6
#[tokio::test(flavor = "multi_thread")]
async fn ws_release() {
    let (daemon, repo) = with_repo().await;
    let created = create(&daemon, &repo).await;
    let id = created["id"].as_str().unwrap();
    let path = created["path"].as_str().unwrap();

    let output = run(reef(&daemon), &["-o", "text", "ws", "release", &id[..6]]).await;
    output.clone().assert().success();
    assert_eq!(stdout(&output), "");
    assert_eq!(stderr(&output), format!("released {id}\n"));
    assert!(!Path::new(path).exists());

    assert_eq!(
        json(&run(reef(&daemon), &["ws", "list"]).await),
        Value::Array(vec![])
    );
    let all = json(&run(reef(&daemon), &["-o", "json", "ws", "list", "--all"]).await);
    assert_eq!(all[0]["id"], id);
    assert_eq!(all[0]["state"], "released");
    assert_eq!(all[0]["lease"]["state"], "ended");
    assert_eq!(all[0]["lease"]["end_reason"], "released");

    // JSON mode prints the release's result instead of the note.
    let second = create(&daemon, &repo).await;
    let second_id = second["id"].as_str().unwrap();
    let output = run(reef(&daemon), &["ws", "release", second_id]).await;
    let value = json(&output);
    assert_eq!(value["id"], second_id);
    assert_eq!(value["snapshot_taken"], true);
    assert_eq!(stderr(&output), "");
}

/// `ws move` (R1.06): a new change on the workspace's own, after a final
/// snapshot that holds its edit; same id and path, the path printed in
/// text mode.
#[tokio::test(flavor = "multi_thread")]
async fn ws_move() {
    let (daemon, repo) = with_repo().await;
    let created = create(&daemon, &repo).await;
    let id = created["id"].as_str().unwrap();
    let path = created["path"].as_str().unwrap();
    let change = created["change_id"].as_str().unwrap();
    std::fs::write(Path::new(path).join("edit.txt"), "kept\n").unwrap();

    let value = json(&run(reef(&daemon), &["ws", "move", path, "--new-on", change]).await);
    assert_eq!(value["id"], id);
    assert_eq!(value["path"], path);
    assert_ne!(value["change_id"], change);
    assert!(value["final_op_id"].is_string(), "{value}");
    assert!(value["op_id"].is_string(), "{value}");
    assert_eq!(value["files_added"], 0, "the same tree: {value}");
    assert!(
        Path::new(path).join("edit.txt").is_file(),
        "on top of the edit"
    );

    let output = run(
        reef(&daemon),
        &["-o", "text", "ws", "move", &id[..6], "--change", change],
    )
    .await;
    output.clone().assert().success();
    assert_eq!(stdout(&output), format!("{path}\n"));

    failed(
        &run(reef(&daemon), &["ws", "move", id]).await,
        2,
        "invalid_argument",
    );
}

// 7
#[tokio::test(flavor = "multi_thread")]
async fn exit_codes() {
    let (daemon, repo) = with_repo().await;
    let created = create(&daemon, &repo).await;
    let id = created["id"].as_str().unwrap();
    json(&run(reef(&daemon), &["ws", "release", id]).await);
    failed(
        &run(reef(&daemon), &["ws", "release", id]).await,
        5,
        "conflict",
    );

    let output = run(
        reef(&daemon),
        &["--socket", "/nonexistent/reef.sock", "repo", "list"],
    )
    .await;
    let text = failed(&output, 6, "unavailable");
    assert!(text.contains("daemon is not running"), "{text}");
    // R1.26: the fix, with the flag that chose the socket.
    assert!(
        text.contains("\nnext: reef --socket /nonexistent/reef.sock daemon start\n"),
        "{text}"
    );
    let value: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(
        value["error"]["next"],
        serde_json::json!([
            "reef",
            "--socket",
            "/nonexistent/reef.sock",
            "daemon",
            "start"
        ])
    );
    assert!(value["error"]["hint"].is_string(), "{value}");

    let text = failed(
        &run(reef(&daemon), &["ws", "create", "--change"]).await,
        2,
        "invalid_argument",
    );
    assert!(text.contains("--change"), "clap's own message: {text}");
    // A missing subcommand: clap prints help, the JSON names the problem.
    let output = run(reef(&daemon), &["ws"]).await;
    output.clone().assert().code(2);
    assert!(stderr(&output).contains("Usage:"), "{}", stderr(&output));
    let value: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(value["error"]["kind"], "invalid_argument");
    assert_eq!(
        value["error"]["message"],
        "a subcommand is required; see --help"
    );
    assert_eq!(value["error"]["hint"], "Usage: reef ws [OPTIONS] <COMMAND>");
    // A guess at "where am I" points at `reef here` (RX.07), in both modes;
    // the same word under a noun keeps the usage line. (`status` became a
    // command in R2.27.)
    let output = run(reef(&daemon), &["info"]).await;
    let text = stderr(&output);
    output.clone().assert().code(2);
    assert!(text.contains("\nnext: reef here\n"), "{text}");
    let value: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(value["error"]["kind"], "invalid_argument");
    assert_eq!(value["error"]["message"], "unrecognized subcommand 'info'");
    assert_eq!(
        value["error"]["hint"],
        "Reef has no `info`; `reef here` shows the workspace you are in and its change."
    );
    assert_eq!(value["error"]["next"], serde_json::json!(["reef", "here"]));
    let output = run(
        reef(&daemon),
        &["-o", "text", "--state-dir", "/nonexistent/state", "whoami"],
    )
    .await;
    output.clone().assert().code(2);
    assert_eq!(stdout(&output), "");
    let text = stderr(&output);
    assert!(
        text.contains("\nhint: Reef has no `whoami`; `reef here`"),
        "{text}"
    );
    // `next` asks the daemon this command line named.
    assert!(
        text.ends_with("\nnext: reef --state-dir /nonexistent/state here\n"),
        "{text}"
    );
    let output = run(reef(&daemon), &["ws", "info"]).await;
    let value: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(value["error"]["hint"], "Usage: reef ws [OPTIONS] <COMMAND>");
    assert!(value["error"].get("next").is_none(), "{value}");
    // `-o text` keeps stdout empty on a usage error.
    let output = run(reef(&daemon), &["-o", "text", "ws", "create", "--change"]).await;
    output.clone().assert().code(2);
    assert_eq!(stdout(&output), "");
}

/// SIGTERMs the daemon named by a state directory's pid file on drop, so a
/// failing autostart test leaves nothing running.
struct StopOnDrop(PathBuf);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        if let Some(pid) = std::fs::read_to_string(self.0.join("daemon.pid"))
            .ok()
            .and_then(|text| text.trim().parse::<i32>().ok())
            .filter(|pid| *pid != i32::try_from(std::process::id()).unwrap())
        {
            let _ = kill(Pid::from_raw(pid), Signal::SIGTERM);
        }
    }
}

/// A short temporary directory, for socket paths.
fn short_tempdir() -> TempDir {
    tempfile::Builder::new()
        .prefix("reef-")
        .tempdir_in(short_tmp())
        .unwrap()
}

// 8
#[test]
fn autostart_spawns_daemon() {
    let tmp = short_tempdir();
    let state = tmp.path().join("state");
    // A copy of `reef` with this build's `reef-daemon` beside it and
    // nothing on PATH, so the daemon started is never a stale `reef-daemon`
    // from another build.
    let bin = tmp.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let exe = bin.join("reef");
    std::fs::copy(env!("CARGO_BIN_EXE_reef"), &exe).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    common::daemon_beside(&bin);
    let _guard = StopOnDrop(state.clone());
    let reef = || {
        let mut command = Command::new(&exe);
        for var in [
            "REEF_SOCKET",
            "REEF_CONFIG",
            "REEF_LOG",
            "RUST_LOG",
            "REEF_AGENT",
            "REEF_MODEL",
            "REEF_TASK",
            "AI_AGENT",
            "CLAUDECODE",
            "CLAUDE_CODE_SESSION_ID",
        ] {
            command.env_remove(var);
        }
        command.env("REEF_STATE_DIR", &state).env("PATH", &bin);
        command
    };

    let output = reef().args(["repo", "list"]).output().unwrap();
    assert_eq!(json(&output), Value::Array(vec![]));
    let text = stderr(&output);
    let pid: u32 = text
        .strip_prefix("reef: started daemon (pid ")
        .and_then(|rest| rest.strip_suffix(")\n"))
        .unwrap_or_else(|| panic!("{text:?}"))
        .parse()
        .unwrap();
    let pid_file = state.join("daemon.pid");
    assert_eq!(
        std::fs::read_to_string(&pid_file).unwrap().trim(),
        pid.to_string()
    );

    let status = json(&reef().args(["daemon", "status"]).output().unwrap());
    assert_eq!(status["pid"], pid);
    assert_eq!(status["repositories"], 0);
    let output = reef().args(["daemon", "start"]).output().unwrap();
    common::schema::check(&["daemon", "start"], &output);
    assert_eq!(json(&output)["pid"], pid);
    assert!(
        stderr(&output).contains("already running"),
        "{}",
        stderr(&output)
    );

    // A pid file that disagrees with the daemon: refused, nothing signalled.
    std::fs::write(&pid_file, "1\n").unwrap();
    let output = reef().args(["daemon", "stop"]).output().unwrap();
    common::schema::check(&["daemon", "stop"], &output);
    let text = failed(&output, 5, "conflict");
    assert!(text.contains("not signalling"), "{text}");
    std::fs::write(&pid_file, format!("{pid}\n")).unwrap();

    // Stopped through `--socket` from a CLI on another state directory: the
    // daemon's own pid file, in the state directory it reports, agrees.
    let elsewhere = tmp.path().join("elsewhere");
    let socket = status["socket"].as_str().unwrap().to_owned();
    let started = Instant::now();
    let output = reef()
        .env("REEF_STATE_DIR", &elsewhere)
        .args(["-o", "text", "--socket", &socket, "daemon", "stop"])
        .output()
        .unwrap();
    output.clone().assert().success();
    assert!(started.elapsed() < Duration::from_secs(15));
    assert_eq!(stderr(&output), format!("stopped daemon (pid {pid})\n"));
    assert!(!pid_file.exists());
    // `stop` returns once the pid file is gone and the socket refuses, the
    // last step of shutdown; the process may take a moment more to exit and
    // be reaped, longer on a loaded runner.
    let pid = Pid::from_raw(i32::try_from(pid).unwrap());
    let deadline = Instant::now() + Duration::from_secs(10);
    while kill(pid, None) != Err(Errno::ESRCH) {
        assert!(
            Instant::now() < deadline,
            "pid {pid} still exists 10 s after stop"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let output = reef().args(["daemon", "status"]).output().unwrap();
    failed(&output, 6, "unavailable");
}

// #162
/// While another process holds the daemon's instance lock and nothing
/// answers on the socket, as while a daemon drains at shutdown or runs its
/// migrations at start, a command waits instead of starting a daemon that
/// would lose the lock and exit; once the lock is let go, it starts one. A
/// pid file naming a live process that holds no lock (a pid reused after a
/// crash) is not waited for.
#[test]
fn autostart_waits_while_the_lock_is_held() {
    let tmp = short_tempdir();
    let state = tmp.path().join("state");
    std::fs::create_dir(&state).unwrap();
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
    let bin = tmp.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let exe = bin.join("reef");
    std::fs::copy(env!("CARGO_BIN_EXE_reef"), &exe).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    common::daemon_beside(&bin);
    let _guard = StopOnDrop(state.clone());
    let reef = || {
        let mut command = std::process::Command::new(&exe);
        for var in [
            "REEF_SOCKET",
            "REEF_CONFIG",
            "REEF_LOG",
            "RUST_LOG",
            "REEF_AGENT",
            "REEF_MODEL",
            "REEF_TASK",
            "AI_AGENT",
            "CLAUDECODE",
            "CLAUDE_CODE_SESSION_ID",
        ] {
            command.env_remove(var);
        }
        command
            .env("REEF_STATE_DIR", &state)
            .env("PATH", &bin)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    };

    // A live process at the pid file's pid, holding no lock: started at once.
    let mut other = std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .unwrap();
    std::fs::write(state.join("daemon.pid"), format!("{}\n", other.id())).unwrap();
    let output = reef().args(["repo", "list"]).output().unwrap();
    assert_eq!(json(&output), Value::Array(vec![]), "{}", stderr(&output));
    let _ = other.kill();
    let _ = other.wait();
    reef()
        .args(["daemon", "stop"])
        .output()
        .unwrap()
        .assert()
        .success();

    // The lock held, as by a daemon that does not answer.
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(state.join("daemon.lock"))
        .unwrap();
    lock.lock().unwrap();
    let mut waiting = reef().args(["repo", "list"]).spawn().unwrap();
    // Before #162 the started daemon lost the lock and the command failed
    // within about a second; it waits up to 15 s now.
    std::thread::sleep(Duration::from_secs(3));
    assert!(
        waiting.try_wait().unwrap().is_none(),
        "the command ended while the lock was held: {}",
        stderr(&waiting.wait_with_output().unwrap())
    );
    lock.unlock().unwrap();
    let output = waiting.wait_with_output().unwrap();
    assert_eq!(json(&output), Value::Array(vec![]), "{}", stderr(&output));
    // It said what it waited for (#786).
    let text = stderr(&output);
    assert!(text.starts_with("reef: waiting up to "), "{text}");
    assert!(text.contains("\nreef: started daemon (pid "), "{text}");
}

// 9
#[test]
fn daemon_stop_refuses_stale_pid() {
    let tmp = short_tempdir();
    let state = tmp.path().join("state");
    std::fs::create_dir(&state).unwrap();
    std::fs::write(
        state.join("daemon.pid"),
        format!("{}\n", std::process::id()),
    )
    .unwrap();
    let output = reef_in(&state).args(["daemon", "stop"]).output().unwrap();
    let text = failed(&output, 3, "not_found");
    assert!(text.contains("no daemon answering"), "{text}");
    assert!(text.contains("was not signalled"), "{text}");
    // Still here, so not signalled.
}

// 10
#[test]
fn completions_generate() {
    let tmp = tempfile::tempdir().unwrap();
    let output = reef_in(tmp.path())
        .args(["completions", "bash"])
        .output()
        .unwrap();
    output.clone().assert().success();
    assert!(stdout(&output).contains("reef"));
    let output = reef_in(tmp.path())
        .args(["completions", "zsh"])
        .output()
        .unwrap();
    assert!(stdout(&output).contains("#compdef reef"));
}

/// A copy of `reef` in `<tmp>/bin`, with nothing beside it.
fn lone_reef(tmp: &Path) -> PathBuf {
    let bin = tmp.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let exe = bin.join("reef");
    std::fs::copy(env!("CARGO_BIN_EXE_reef"), &exe).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    exe
}

/// `exe` with a clean environment, `PATH` its own directory only.
fn lone_command(exe: &Path, state: &Path) -> std::process::Command {
    let mut command = std::process::Command::new(exe);
    for var in [
        "REEF_SOCKET",
        "REEF_CONFIG",
        "REEF_LOG",
        "RUST_LOG",
        "REEF_OUTPUT",
        "REEF_AGENT",
        "REEF_MODEL",
        "REEF_TASK",
        "AI_AGENT",
        "CLAUDECODE",
        "CLAUDE_CODE_SESSION_ID",
    ] {
        command.env_remove(var);
    }
    command
        .env("REEF_STATE_DIR", state)
        .env("PATH", exe.parent().unwrap());
    command
}

/// R2.05 test 3: `reef daemon run` is an `exec` of `reef-daemon
/// --foreground` with the path flags: the same pid, and its exit code.
#[test]
fn daemon_run_execs_reef_daemon() {
    let tmp = short_tempdir();
    let state = tmp.path().join("state");
    let exe = lone_reef(tmp.path());
    let script = exe.with_file_name("reef-daemon");
    std::fs::write(
        &script,
        "#!/bin/sh\necho \"pid $$\"\necho \"args $*\"\necho \"state $REEF_STATE_DIR\"\nexit 7\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let child = lone_command(&exe, &state)
        .args(["--state-dir", state.to_str().unwrap(), "daemon", "run"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(7), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        format!(
            "pid {pid}\nargs --foreground --state-dir {}\nstate {}\n",
            state.display(),
            state.display()
        )
    );
}

/// R2.05 test 4: a `reef` with no `reef-daemon` beside it or on `PATH`
/// cannot start a daemon, run one, or show its configuration: exit 3,
/// naming the fix, and nothing created.
#[test]
fn no_daemon_binary() {
    let tmp = short_tempdir();
    let state = tmp.path().join("state");
    let exe = lone_reef(tmp.path());
    for args in [
        &["repo", "list"][..],
        &["daemon", "run"],
        &["config", "show"],
        &["restore", "/nonexistent"],
    ] {
        let output = lone_command(&exe, &state)
            .arg("-o")
            .arg("json")
            .args(args)
            .output()
            .unwrap();
        let text = failed(&output, 3, "not_found");
        assert!(text.contains("no reef-daemon beside"), "{args:?}: {text}");
        let value: Value = serde_json::from_str(&stdout(&output)).unwrap();
        let hint = value["error"]["hint"].as_str().unwrap();
        assert!(
            hint.contains("reef-daemon")
                && hint.contains("cargo install")
                && hint.contains("reef-vcs reef-daemon"),
            "{hint}"
        );
        assert!(!state.exists(), "{args:?} created the state directory");
    }
}

/// R2.05 test 6: a `reef-daemon` that fails without its error object is
/// an internal error naming it.
#[test]
fn helper_without_an_error_object() {
    let tmp = short_tempdir();
    let state = tmp.path().join("state");
    let exe = lone_reef(tmp.path());
    let script = exe.with_file_name("reef-daemon");
    std::fs::write(&script, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let output = lone_command(&exe, &state)
        .args(["-o", "json", "config", "show"])
        .output()
        .unwrap();
    let text = failed(&output, 1, "internal");
    assert!(text.contains(&script.display().to_string()), "{text}");
}

/// R2.05 test 9: the CLI reads three keys of `config.toml` and ignores the
/// rest, which only the daemon validates.
#[tokio::test(flavor = "multi_thread")]
async fn client_ignores_keys_it_does_not_read() {
    let daemon = TestDaemon::start().await;
    std::fs::write(
        daemon.state_dir().join("config.toml"),
        "[watcher]\nno_such_key = 1\n",
    )
    .unwrap();
    let output = run(reef(&daemon), &["ws", "list"]).await;
    assert_eq!(json(&output), Value::Array(vec![]));
    // The daemon's own view still refuses it.
    let output = run(reef(&daemon), &["-o", "json", "config", "show"]).await;
    let text = failed(&output, 2, "invalid_argument");
    assert!(text.contains("unknown key `watcher.no_such_key`"), "{text}");
}

/// The agent of the operation that created workspace `id`.
async fn create_agent(client: &reef_client::Client, repo: &str, id: &str) -> String {
    use reef_api::v1::{ListOperationsRequest, OperationFilter, OperationKind};
    let page = client
        .list_operations_page(ListOperationsRequest {
            repo: repo.to_owned(),
            filter: Some(OperationFilter {
                workspaces: vec![id.to_owned()],
                kinds: vec![OperationKind::CreateWorkspace.into()],
                ..OperationFilter::default()
            }),
            ..ListOperationsRequest::default()
        })
        .await
        .unwrap();
    assert_eq!(page.operations.len(), 1, "{page:?}");
    page.operations[0].agent.clone()
}

/// R2.05 test 10: `--agent`, else `REEF_AGENT`, names every operation the
/// CLI causes; with neither the daemon records the owner. A bad name is
/// refused before any call.
#[tokio::test(flavor = "multi_thread")]
async fn agent_names_operations() {
    let (daemon, repo) = with_repo().await;
    let client = reef_client::Client::connect(&daemon.state_dir().join("daemon.sock"))
        .await
        .unwrap();
    let create = |agent_flag: Option<&'static str>, agent_env: Option<&'static str>| {
        let mut command = reef(&daemon);
        if let Some(agent) = agent_env {
            command.env("REEF_AGENT", agent);
        }
        if let Some(agent) = agent_flag {
            command.args(["--agent", agent]);
        }
        command.args(["ws", "create", "--repo", &repo.id]);
        run(command, &[])
    };
    for (flag, env, expected) in [
        (Some("bot-1"), None, "bot-1"),
        (None, Some("bot-2"), "bot-2"),
        (Some("bot-3"), Some("bot-2"), "bot-3"),
    ] {
        let ws = json(&create(flag, env).await);
        let id = ws["id"].as_str().unwrap();
        assert_eq!(create_agent(&client, &repo.id, id).await, expected);
    }
    let ws = json(&create(None, None).await);
    assert_eq!(
        create_agent(&client, &repo.id, ws["id"].as_str().unwrap()).await,
        ws["owner"].as_str().unwrap()
    );

    let long = "x".repeat(257);
    for bad in ["bot\u{1}", long.as_str()] {
        let output = run(reef(&daemon), &["--agent", bad, "ws", "list"]).await;
        failed(&output, 2, "invalid_argument");
        let value: Value = serde_json::from_str(&stdout(&output)).unwrap();
        assert_eq!(value["error"]["reason"], "INVALID_AGENT", "{value}");
        assert!(
            value["error"]["hint"]
                .as_str()
                .unwrap()
                .contains("REEF_AGENT"),
            "{value}"
        );
    }
    // Refused before the socket is tried: no daemon, and still exit 2.
    let tmp = short_tempdir();
    let output = reef_in(&tmp.path().join("state"))
        .args(["--no-autostart", "--agent", "bot\u{1}", "ws", "list"])
        .output()
        .unwrap();
    failed(&output, 2, "invalid_argument");
}

/// R2.05 test 12: a path in no registered repository, and a repository or
/// workspace that does not exist, carry a reason.
#[tokio::test(flavor = "multi_thread")]
async fn not_found_reasons() {
    let (daemon, _repo) = with_repo().await;
    let reason = |output: &Output| -> Value {
        let value: Value = serde_json::from_str(&stdout(output)).unwrap();
        value["error"]["reason"].clone()
    };
    let plain = plain_git_repo(&daemon);
    let output = run(
        reef(&daemon),
        &[
            "--no-register",
            "ws",
            "create",
            "--repo",
            plain.to_str().unwrap(),
        ],
    )
    .await;
    failed(&output, 3, "not_found");
    assert_eq!(reason(&output), "REPOSITORY_NOT_REGISTERED");
    assert_eq!(next_of(&output)[..3], ["reef", "repo", "register"]);

    let output = run(reef(&daemon), &["ws", "inspect", "abcdabcdabcdabcd"]).await;
    failed(&output, 3, "not_found");
    assert_eq!(reason(&output), "WORKSPACE_NOT_FOUND");

    let output = run(reef(&daemon), &["ws", "list", "--repo", "abcd"]).await;
    failed(&output, 3, "not_found");
    assert_eq!(reason(&output), "REPOSITORY_NOT_FOUND");
}

// #419: a deleted checkout names its directory and the way out. `next` is
// never `reef repo forget`, which would delete a record whose disk is only
// unmounted.
#[tokio::test(flavor = "multi_thread")]
async fn a_repository_whose_directory_is_gone_says_so() {
    let (daemon, repo) = with_repo().await;
    let root = repo.root.to_str().unwrap().to_owned();
    std::fs::remove_dir_all(&repo.root).unwrap();
    let daemon = daemon.restart().await;

    let output = run(reef(&daemon), &["status", "--repo", &repo.id]).await;
    failed(&output, 6, "unavailable");
    let error: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(error["error"]["reason"], "REPOSITORY_DIRECTORY_GONE");
    assert_eq!(next_of(&output), ["reef", "repo", "list"]);

    let output = run(reef(&daemon), &["-o", "json", "inbox"]).await;
    let inbox: Value = serde_json::from_str(&stdout(&output)).unwrap();
    let gone = &inbox["failed"][0];
    assert_eq!(gone["reason"], "REPOSITORY_DIRECTORY_GONE", "{inbox}");
    assert!(gone["message"].as_str().unwrap().contains(&root), "{inbox}");
    assert!(
        gone["hint"].as_str().unwrap().contains("mount it"),
        "{inbox}"
    );
    assert_eq!(gone["next"], "reef repo list");
    let text = stdout(&run(reef(&daemon), &["-o", "text", "inbox"]).await);
    assert!(text.contains("  next: reef repo list"), "{text}");
    let watched = run(
        reef(&daemon),
        &["-o", "json", "inbox", "watch", "--for", "0"],
    )
    .await;
    let line: Value = serde_json::from_str(stdout(&watched).lines().next().unwrap()).unwrap();
    assert_eq!(line["error"]["next"], "reef repo list", "{line}");

    let output = run(reef(&daemon), &["repo", "forget", &repo.id]).await;
    assert!(output.status.success(), "{}", stdout(&output));
    let output = run(reef(&daemon), &["-o", "json", "inbox"]).await;
    let inbox: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(inbox["failed"], serde_json::json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn repo_forget() {
    let (daemon, repo) = with_repo().await;
    let created = create(&daemon, &repo).await;
    // Refused while a workspace is active.
    failed(
        &run(reef(&daemon), &["repo", "forget", &repo.id]).await,
        5,
        "conflict",
    );
    json(
        &run(
            reef(&daemon),
            &["ws", "release", created["id"].as_str().unwrap()],
        )
        .await,
    );
    // By path, in text mode: a note naming the full id.
    let output = run(
        reef(&daemon),
        &["-o", "text", "repo", "forget", repo.root.to_str().unwrap()],
    )
    .await;
    output.clone().assert().success();
    assert_eq!(stdout(&output), "");
    assert_eq!(stderr(&output), format!("forgot {}\n", repo.id));
    assert_eq!(
        json(&run(reef(&daemon), &["repo", "list"]).await),
        Value::Array(vec![])
    );
    failed(
        &run(reef(&daemon), &["repo", "forget", &repo.id]).await,
        3,
        "not_found",
    );
}

/// `reef restore` (R1.18) is offline: a backup that is not there fails
/// with `not_found` and no daemon is started.
#[test]
fn restore_never_starts_a_daemon() {
    let tmp = short_tempdir();
    let state = tmp.path().join("state");
    let missing = tmp.path().join("no-backup");
    let output = reef_in(&state)
        .args(["restore", missing.to_str().unwrap()])
        .output()
        .unwrap();
    let text = failed(&output, 3, "not_found");
    assert!(text.contains("manifest.json"), "{text}");
    assert!(!state.exists(), "no daemon was started");
}

/// `reef backup` (R1.18) writes a backup and prints its manifest; a second
/// into the same directory is `already_exists`; `reef restore` refuses
/// while the daemon runs and names the command that stops it.
#[tokio::test(flavor = "multi_thread")]
async fn backup_then_restore_refuses_a_running_daemon() {
    let (daemon, repo) = with_repo().await;
    let dest = daemon.tmp.path().join("backup");
    let dest_text = dest.to_str().unwrap();
    let manifest = json(&run(reef(&daemon), &["backup", dest_text]).await);
    assert_eq!(manifest["complete"], true, "{manifest}");
    assert_eq!(manifest["repos"][0]["id"], repo.id.as_str(), "{manifest}");
    assert!(dest.join("manifest.json").is_file());
    assert!(dest.join("reef.sqlite3").is_file());

    let again = run(reef(&daemon), &["backup", dest_text]).await;
    failed(&again, 4, "already_exists");

    let restore = run(reef(&daemon), &["restore", dest_text, "--force"]).await;
    failed(&restore, 6, "unavailable");
    let value: Value = serde_json::from_str(&stdout(&restore)).unwrap();
    assert_eq!(
        value["error"]["next"],
        serde_json::json!(["reef", "daemon", "stop"]),
        "{value}"
    );
}

/// #746: `reef backup` and `reef restore` name the git data a backup does not hold.
#[tokio::test(flavor = "multi_thread")]
async fn backup_and_restore_name_what_they_leave_out() {
    let (daemon, repo) = with_repo().await;
    let borrowed = daemon.tmp.path().join("borrowed");
    std::fs::create_dir(&borrowed).unwrap();
    let borrowed = std::fs::canonicalize(borrowed).unwrap();
    let objects_info = repo.root.join(".jj/repo/store/git/objects/info");
    std::fs::create_dir_all(&objects_info).unwrap();
    let listed = format!("{}\n", borrowed.display());
    std::fs::write(objects_info.join("alternates"), listed).unwrap();
    let named = borrowed.display().to_string();

    let dest = daemon.tmp.path().join("backup");
    let output = run(reef(&daemon), &["backup", dest.to_str().unwrap()]).await;
    let manifest = json(&output);
    assert_eq!(
        manifest["repos"][0]["left_out"][0],
        named.as_str(),
        "{manifest}"
    );
    let said = stderr(&output);
    assert!(said.contains("warning: repository "), "{said}");
    assert!(said.contains(&named), "{said}");
    assert!(said.contains("keep a copy of it"), "{said}");

    let into = daemon.tmp.path().join("restored");
    let output = run(
        reef(&daemon),
        &[
            "restore",
            dest.to_str().unwrap(),
            "--into",
            into.to_str().unwrap(),
        ],
    )
    .await;
    let report = json(&output);
    assert_eq!(
        report["repos"][0]["left_out"][0],
        named.as_str(),
        "{report}"
    );
    let said = stderr(&output);
    assert!(said.contains("warning: repository "), "{said}");
    assert!(said.contains(&named), "{said}");
}

/// #746: a backup that leaves a repository out prints its manifest, names
/// the repository, and exits 8; `reef restore` says it was not restored.
#[tokio::test(flavor = "multi_thread")]
async fn a_partial_backup_prints_its_manifest_and_fails() {
    let (daemon, repo) = with_repo().await;
    std::fs::write(repo.root.join(".jj/repo/op_heads/type"), "damaged").unwrap();
    let dest = daemon.tmp.path().join("backup");
    let output = run(reef(&daemon), &["backup", dest.to_str().unwrap()]).await;
    assert_eq!(output.status.code(), Some(8), "{output:?}");
    let manifest: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(manifest["complete"], true, "{manifest}");
    assert_eq!(manifest["missing"][0]["id"], repo.id.as_str(), "{manifest}");
    let said = stderr(&output);
    assert!(
        said.contains(&format!("error: repository {} at ", repo.id)),
        "{said}"
    );
    assert!(said.contains("was not backed up"), "{said}");
    assert!(said.contains("reef repo forget"), "{said}");

    let restore_state = daemon.tmp.path().join("restored");
    let restore = run(
        reef(&daemon),
        &[
            "restore",
            dest.to_str().unwrap(),
            "--into",
            restore_state.to_str().unwrap(),
        ],
    )
    .await;
    let report = json(&restore);
    assert_eq!(report["missing"][0]["id"], repo.id.as_str(), "{report}");
    assert!(stderr(&restore).contains("was not restored"), "{report}");

    // `--repo` finds a repository the backup lists as missing, by a prefix of its id.
    let other_state = daemon.tmp.path().join("other");
    let named = run(
        reef(&daemon),
        &[
            "restore",
            dest.to_str().unwrap(),
            "--repo",
            &repo.id[..8],
            "--into",
            other_state.to_str().unwrap(),
        ],
    )
    .await;
    let said = failed(&named, 3, "not_found");
    assert!(said.contains("has no copy of repository"), "{said}");

    // The hint's way out: without the damaged repository the backup is whole.
    json(&run(reef(&daemon), &["repo", "forget", repo.id.as_str()]).await);
    let next = daemon.tmp.path().join("next");
    let manifest = json(&run(reef(&daemon), &["backup", next.to_str().unwrap()]).await);
    assert_eq!(manifest["missing"], serde_json::json!([]), "{manifest}");
}

/// #746: however many repositories a backup leaves out, the command still exits 8, prints the
/// manifest, and names each one.
#[tokio::test(flavor = "multi_thread")]
async fn a_partial_backup_names_fifty_repositories() {
    let (daemon, first) = with_repo().await;
    daemon.handle.state().manager.scheduler().pause_watcher();
    let mut repos = vec![(first.id.clone(), first.root.clone())];
    for index in 1..50 {
        let root = daemon.tmp.path().join(format!("repo-{index}"));
        std::fs::create_dir(&root).unwrap();
        let at = root.clone();
        tokio::task::spawn_blocking(move || {
            pollster::block_on(reef_lib::jj::Repo::init_colocated_git(
                &at,
                &test_settings(),
            ))
            .unwrap();
        })
        .await
        .unwrap();
        let registered = daemon
            .client
            .register_repository(&root, IfNotJj::Fail)
            .await
            .unwrap();
        repos.push((registered.repository.unwrap().id, root));
    }
    for (_, root) in &repos {
        std::fs::remove_dir_all(root.join(".jj/repo/op_heads")).unwrap();
    }

    let dest = daemon.tmp.path().join("backup");
    let output = run(reef(&daemon), &["backup", dest.to_str().unwrap()]).await;
    assert_eq!(output.status.code(), Some(8), "{output:?}");
    let manifest: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(manifest["complete"], true, "{manifest}");
    assert_eq!(manifest["missing"].as_array().unwrap().len(), 50);
    let said = stderr(&output);
    for (id, _) in &repos {
        assert!(
            said.contains(&format!("error: repository {id} at ")),
            "{id} is not named: {said}"
        );
    }
}

/// `ws gc --dry-run` (R1.17, moved here from R1.22 with the subcommand):
/// on a fresh daemon it reports every category with zero bytes and exits
/// 0; with a repository, one line for it.
#[tokio::test(flavor = "multi_thread")]
async fn ws_gc_dry_run() {
    let daemon = TestDaemon::start().await;
    let value = json(&run(reef(&daemon), &["ws", "gc", "--dry-run"]).await);
    assert_eq!(value, serde_json::json!([]));
    let output = run(reef(&daemon), &["-o", "text", "ws", "gc", "--dry-run"]).await;
    output.clone().assert().success();
    assert_eq!(
        stdout(&output),
        "total (dry run): jj 0 B -> 0 B, bases 0 removed (0 B), workspaces 0 rows (0 B), stores 0, evidence 0 removed, artifacts 0 collected (0 B), 0 B kept, provenance 0 compacted, 0 removed, jobs 0 removed\n"
    );
    daemon.stop().await;

    let (daemon, repo) = with_repo().await;
    let value = json(
        &run(
            reef(&daemon),
            &["ws", "gc", "--dry-run", "--repo", &repo.id],
        )
        .await,
    );
    let reports = value.as_array().unwrap();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0]["repo_id"], repo.id.as_str());
    assert_eq!(reports[0]["dry_run"], true);
    assert_eq!(reports[0]["jj_error"], Value::Null);
    assert!(reports[0]["jj_bytes_before"].as_u64().unwrap() > 0);
    let output = run(reef(&daemon), &["-o", "text", "ws", "gc", "--dry-run"]).await;
    output.clone().assert().success();
    let text = stdout(&output);
    assert!(
        text.starts_with(&format!("repo {} (dry run): jj ", repo.id)),
        "{text}"
    );
    assert_eq!(text.lines().count(), 2, "{text}");
}

/// Writes `files` at the registered root and snapshots its `default`
/// workspace, which a build without `--rev` builds from.
async fn commit_at_root(root: &Path, files: &[(&str, &str)]) {
    for (path, contents) in files {
        std::fs::write(root.join(path), contents).unwrap();
    }
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || {
        pollster::block_on(async {
            let settings = test_settings();
            let mut repo = reef_lib::jj::Repo::open(&root, &settings).await.unwrap();
            repo.snapshot("edit reef.toml").await.unwrap();
        });
    })
    .await
    .unwrap();
}

/// A `reef.toml` with store `deps` built by `sh -c <script>`.
fn store_spec(script: &str) -> String {
    format!(
        "[[store]]\nname = \"deps\"\nlockfile = \"deps.lock\"\nmount = \"vendor/deps\"\nbuild = [\"sh\", \"-c\", {script:?}]\n"
    )
}

/// RX.01 test 10 (S-03): `store build` shows the command the daemon runs,
/// from the repository's `reef.toml`, on stderr before its output, in
/// either mode.
#[tokio::test(flavor = "multi_thread")]
async fn store_build_prints_the_command_first() {
    let (daemon, repo) = with_repo().await;
    let spec = format!(
        "{}[store.env]\nNODE_ENV = \"production\"\n",
        store_spec("echo first >&2; mkdir -p \"$REEF_STORE_DIR\"")
    );
    commit_at_root(&repo.root, &[("reef.toml", &spec), ("deps.lock", "v1\n")]).await;
    for mode in ["text", "json"] {
        let output = run(
            reef(&daemon),
            &[
                "-o", mode, "store", "build", "deps", "--force", "--repo", &repo.id,
            ],
        )
        .await;
        output.clone().assert().success();
        let text = stderr(&output);
        let mut lines = text.lines();
        let first = lines.next().unwrap_or_default();
        assert!(
            first.starts_with("reef: building deps at ")
                && first.ends_with(": sh -c 'echo first >&2; mkdir -p \"$REEF_STORE_DIR\"'"),
            "{mode}: {text}"
        );
        assert_eq!(
            lines.next(),
            Some("reef: env: NODE_ENV=production"),
            "{mode}: {text}"
        );
        assert_eq!(lines.next(), Some("first"), "{mode}: {text}");
    }
}

/// `store build` and `store list` (R1.20) in JSON and text: the build's
/// output streams through (all on stderr in JSON mode), JSON mode prints
/// one result, and a failed build exits with its command's code.
#[tokio::test(flavor = "multi_thread")]
async fn store_build_and_list() {
    let (daemon, repo) = with_repo().await;
    let spec = store_spec("echo to-stdout; echo to-stderr >&2; mkdir -p \"$REEF_STORE_DIR\"");
    commit_at_root(&repo.root, &[("reef.toml", &spec), ("deps.lock", "v1\n")]).await;

    let output = run(
        reef(&daemon),
        &["store", "build", "deps", "--repo", &repo.id],
    )
    .await;
    let value = json(&output);
    assert_eq!(value["name"], "deps");
    assert_eq!(value["sealed"], true);
    assert_eq!(value["exit_code"], 0);
    assert_eq!(value["already_built"], false);
    let text = stderr(&output);
    assert!(
        text.contains("to-stdout") && text.contains("to-stderr"),
        "{text}"
    );

    let output = run(
        reef(&daemon),
        &["-o", "text", "store", "build", "deps", "--repo", &repo.id],
    )
    .await;
    output.clone().assert().success();
    assert!(
        stderr(&output).contains("is already built at"),
        "{}",
        stderr(&output)
    );
    assert_eq!(stdout(&output), "");

    let output = run(
        reef(&daemon),
        &[
            "-o", "text", "store", "build", "deps", "--force", "--repo", &repo.id,
        ],
    )
    .await;
    output.clone().assert().success();
    assert_eq!(stdout(&output), "to-stdout\n");
    let text = stderr(&output);
    assert!(
        text.contains("to-stderr") && text.contains("built store deps"),
        "{text}"
    );

    let listed = json(&run(reef(&daemon), &["store", "list"]).await);
    let listed = listed.as_array().unwrap();
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0]["name"], "deps");
    assert_eq!(listed[0]["in_use_by"], 0);
    assert_eq!(listed[0]["sealed"], true);
    let output = run(reef(&daemon), &["-o", "text", "store", "list"]).await;
    output.clone().assert().success();
    let text = stdout(&output);
    let mut lines = text.lines();
    assert!(lines.next().unwrap().starts_with("NAME"), "{text}");
    assert!(lines.next().unwrap().starts_with("deps "), "{text}");

    // The workspace shows its store.
    let ws = json(&run(reef(&daemon), &["ws", "create", "--repo", &repo.id]).await);
    assert_eq!(ws["stores"][0]["name"], "deps");
    assert_eq!(ws["stores"][0]["mount"], "vendor/deps");

    let failing = store_spec("exit 7");
    commit_at_root(
        &repo.root,
        &[("reef.toml", &failing), ("deps.lock", "v2\n")],
    )
    .await;
    let output = run(
        reef(&daemon),
        &["store", "build", "deps", "--repo", &repo.id],
    )
    .await;
    output.clone().assert().code(7);
    let value: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(value["sealed"], false);
    assert_eq!(value["exit_code"], 7);
    let ws = json(&run(reef(&daemon), &["ws", "create", "--repo", &repo.id]).await);
    assert_eq!(ws["attention"], "store-missing");
    assert_eq!(ws["stores"], serde_json::json!([]));
    assert_eq!(
        ws["next"].as_array().unwrap()[..6],
        ["reef", "store", "build", "deps", "--repo", repo.id.as_str()]
    );
    let ws = json(
        &run(
            reef(&daemon),
            &["ws", "create", "--skip-missing-stores", "--repo", &repo.id],
        )
        .await,
    );
    assert_eq!(ws["attention"], "store-missing");
    let output = run(
        reef(&daemon),
        &["ws", "create", "--require-stores", "--repo", &repo.id],
    )
    .await;
    let text = failed(&output, 6, "unavailable");
    assert!(
        text.contains("\nnext: reef store build deps --repo "),
        "{text}"
    );
}

/// #278: `ws create`, `ws run` and `reef here` name a mounted store as
/// read-only, with the way out; once a symlinked store's link is removed,
/// or replaced by the workspace's own directory, `reef here` stops naming it.
#[tokio::test(flavor = "multi_thread")]
async fn a_mounted_store_is_named_read_only() {
    let (daemon, repo) = with_repo().await;
    let spec = store_spec("mkdir -p \"$REEF_STORE_DIR\" && touch \"$REEF_STORE_DIR/pkg\"");
    commit_at_root(&repo.root, &[("reef.toml", &spec), ("deps.lock", "v1\n")]).await;
    json(
        &run(
            reef(&daemon),
            &["store", "build", "deps", "--repo", &repo.id],
        )
        .await,
    );
    let named = "vendor/deps is the read-only store deps, installed from its lockfile: an install that empties it, such as `npm ci`,";

    let output = run(reef(&daemon), &["ws", "create", "--repo", &repo.id]).await;
    let ws = json(&output);
    let note = stderr(&output);
    assert!(note.contains(&format!("reef: {named}")), "{note}");
    let symlink = ws["stores"][0]["mode"] == "symlink";
    if symlink {
        assert!(
            note.contains("fails with EACCES. To install your own copy, `rm "),
            "{note}"
        );
    }

    let output = run(
        reef(&daemon),
        &["ws", "run", "--repo", &repo.id, "--", "true"],
    )
    .await;
    output.clone().assert().success();
    let note = stderr(&output);
    assert!(note.contains(&format!("reef: {named}")), "{note}");
    // A plain `ws run` releases its workspace on exit, so its way out runs
    // inside the next run, relative to the workspace root, not at a path
    // that is gone. This store's build reads `$REEF_STORE_DIR`, which only
    // the daemon sets, so the note names no install to paste.
    if symlink {
        assert!(
            note.contains("remove the link with `rm vendor/deps` and run the store's install in the same `reef ws run`."),
            "{note}"
        );
        assert!(!note.contains("`rm /"), "{note}");
        assert!(!note.contains("npm ci'"), "{note}");
    }

    let path = PathBuf::from(ws["path"].as_str().unwrap());
    let here = json(&run(reef_at(&daemon, &path), &["-o", "json", "here"]).await);
    let hint = here["hint"].as_str().unwrap();
    assert!(hint.contains(named), "{hint}");

    if symlink {
        let mount = path.join("vendor/deps");
        std::fs::remove_file(&mount).unwrap();
        let here = json(&run(reef_at(&daemon, &path), &["-o", "json", "here"]).await);
        let hint = here["hint"].as_str().unwrap();
        assert!(!hint.contains("read-only store"), "{hint}");
        std::fs::create_dir(&mount).unwrap();
        let here = json(&run(reef_at(&daemon, &path), &["-o", "json", "here"]).await);
        let hint = here["hint"].as_str().unwrap();
        assert!(!hint.contains("read-only store"), "{hint}");
    }
}

/// #602: `reef here` in a `store-missing` workspace names the store and
/// its build, then the move that mounts it once built; a workspace that
/// installed its own copy at the mount gets its step instead.
#[tokio::test(flavor = "multi_thread")]
async fn here_names_a_missing_store_and_its_build() {
    let (daemon, repo) = with_repo().await;
    let spec = store_spec("mkdir -p \"$REEF_STORE_DIR\"");
    commit_at_root(&repo.root, &[("reef.toml", &spec), ("deps.lock", "v1\n")]).await;

    let ws = json(&run(reef(&daemon), &["ws", "create", "--repo", &repo.id]).await);
    assert_eq!(ws["attention"], "store-missing");
    let id = ws["id"].as_str().unwrap();
    let path = PathBuf::from(ws["path"].as_str().unwrap());
    let here = json(&run(reef_at(&daemon, &path), &["-o", "json", "here"]).await);
    let overlay = is_overlay(&here);
    let hint = here["hint"].as_str().unwrap();
    assert!(
        hint.contains("No build of store deps for this lockfile, so vendor/deps is not mounted"),
        "{hint}"
    );
    if overlay {
        assert!(
            hint.contains("the move also deletes ignored files"),
            "{hint}"
        );
    }
    let next: Vec<&str> = here["next"]
        .as_array()
        .unwrap()
        .iter()
        .map(|word| word.as_str().unwrap())
        .collect();
    assert_eq!(here["next"], ws["next"], "the build ws create named");
    assert_eq!(next[..4], ["reef", "store", "build", "deps"], "{here}");

    let inspect = run(reef(&daemon), &["-o", "text", "ws", "inspect", id]).await;
    assert!(
        stdout(&inspect).contains("deps at vendor/deps (not mounted, no build)"),
        "{}",
        stdout(&inspect)
    );

    let mut build = next.clone();
    build.remove(0);
    json(&run(reef(&daemon), &build).await);
    let here = json(&run(reef_at(&daemon, &path), &["-o", "json", "here"]).await);
    if overlay {
        assert_eq!(
            here["next"],
            serde_json::json!(["reef", "ws", "release", id]),
            "{here}"
        );
        let hint = here["hint"].as_str().unwrap();
        assert!(
            hint.contains(&format!(
                "`reef ws move {id} --change @` mounts it at vendor/deps."
            )),
            "{hint}"
        );
        assert!(
            hint.contains("the move also deletes ignored files"),
            "{hint}"
        );
    } else {
        assert_eq!(
            here["next"],
            serde_json::json!(["reef", "ws", "move", id, "--change", "@"]),
            "{here}"
        );
    }
    let moved = json(&run(reef(&daemon), &["ws", "move", id, "--change", "@"]).await);
    assert_eq!(moved["attention"], Value::Null, "{moved}");

    commit_at_root(&repo.root, &[("deps.lock", "v2\n")]).await;
    let ws = json(&run(reef(&daemon), &["ws", "create", "--repo", &repo.id]).await);
    assert_eq!(ws["attention"], "store-missing");
    let path = PathBuf::from(ws["path"].as_str().unwrap());
    std::fs::create_dir_all(path.join("vendor/deps")).unwrap();
    let here = json(&run(reef_at(&daemon, &path), &["-o", "json", "here"]).await);
    assert_ne!(here["next"][1], "store", "{here}");
    assert_ne!(here["next"][2], "inspect", "{here}");
}

/// #623: `reef here` names the path blocking a built store's mount and
/// leaves that store out of the move advice, so running `next` for a store
/// that can mount and reading `reef here` again never sends the blocked
/// store to the move in a loop.
#[tokio::test(flavor = "multi_thread")]
#[expect(
    clippy::too_many_lines,
    reason = "one setup and per-backend checks of the move"
)]
async fn here_names_a_blocked_store_mount_instead_of_looping_to_the_move() {
    let (daemon, repo) = with_repo().await;
    let spec = "[[store]]\nname = \"deps\"\nlockfile = \"deps.lock\"\nmount = \"vendor/deps\"\nbuild = [\"sh\", \"-c\", \"mkdir -p \\\"$REEF_STORE_DIR\\\"\"]\n\n[[store]]\nname = \"tools\"\nlockfile = \"tools.lock\"\nmount = \"local/tools\"\nbuild = [\"sh\", \"-c\", \"mkdir -p \\\"$REEF_STORE_DIR\\\"\"]\n";
    commit_at_root(
        &repo.root,
        &[
            ("reef.toml", spec),
            ("deps.lock", "v1\n"),
            ("tools.lock", "v1\n"),
            (".gitignore", "vendor\n"),
        ],
    )
    .await;

    let ws = json(&run(reef(&daemon), &["ws", "create", "--repo", &repo.id]).await);
    assert_eq!(ws["attention"], "store-missing");
    let id = ws["id"].as_str().unwrap();
    let path = PathBuf::from(ws["path"].as_str().unwrap());
    for store in ["deps", "tools"] {
        json(
            &run(
                reef(&daemon),
                &["store", "build", store, "--repo", &repo.id],
            )
            .await,
        );
    }
    // The store build mounts a scratch workspace from the repository, so
    // the blocking file is written into the workspace after both builds.
    // Ignored, it leaves the workspace change on its work step.
    std::fs::write(path.join("vendor"), "not a directory\n").unwrap();

    let blocking = path.join("vendor").display().to_string();
    let blocked = format!(
        "Store deps now has a build for this lockfile, but its mount vendor/deps is blocked: {blocking} is a file or a symlink, not a directory. Move or remove {blocking}, then run `reef ws move {id} --change @`."
    );
    let is_move = |next: &Value| {
        next.as_array().is_some_and(|words| {
            words.len() >= 3 && words[0] == "reef" && words[1] == "ws" && words[2] == "move"
        })
    };

    let here = json(&run(reef_at(&daemon, &path), &["-o", "json", "here"]).await);
    let overlay = is_overlay(&here);
    let hint = here["hint"].as_str().unwrap();
    if overlay {
        assert_eq!(
            here["next"],
            serde_json::json!(["reef", "ws", "release", id]),
            "{here}"
        );
        assert!(
            hint.contains("the move also deletes ignored files"),
            "{hint}"
        );
    } else {
        assert_eq!(
            here["next"],
            serde_json::json!(["reef", "ws", "move", id, "--change", "@"]),
            "{here}"
        );
    }
    assert!(
        hint.contains(&format!(
            "Store tools now has a build for this lockfile; `reef ws move {id} --change @` mounts it at local/tools."
        )),
        "{hint}"
    );
    assert!(!hint.contains("Stores deps, tools"), "{hint}");
    assert!(hint.contains(&blocked), "{hint}");

    let next: Vec<String> = here["next"]
        .as_array()
        .unwrap()
        .iter()
        .map(|word| word.as_str().unwrap().to_owned())
        .collect();
    if overlay {
        json(&run(reef(&daemon), &["ws", "move", id, "--change", "@"]).await);
    } else {
        json(&run(reef(&daemon), &words(&next[1..])).await);
    }

    let here = json(&run(reef_at(&daemon, &path), &["-o", "json", "here"]).await);
    let hint = here["hint"].as_str().unwrap();
    assert!(!is_move(&here["next"]), "{here}");
    if overlay {
        assert!(
            !path.join("vendor").is_file(),
            "the move deleted the ignored blocker"
        );
        assert!(here.get("missing_stores").is_none(), "{here}");
        assert_eq!(here["attention"], Value::Null, "{here}");
        assert_eq!(
            here["next"],
            serde_json::json!(["reef", "ws", "release", id]),
            "{here}"
        );
        let stores = here["stores"].as_array().unwrap();
        for (name, mount) in [("deps", "vendor/deps"), ("tools", "local/tools")] {
            assert!(
                stores.iter().any(|store| {
                    store["name"] == name && store["mount"] == mount && store["verified"] == true
                }),
                "{name}: {here}"
            );
            assert!(path.join(mount).is_dir(), "{name}: {here}");
        }
        assert!(
            hint.starts_with("Work here; release it when done (a final snapshot is taken first)."),
            "{hint}"
        );
        assert!(
            hint.contains("vendor/deps is the read-only store deps, installed from its lockfile"),
            "{hint}"
        );
        assert!(
            hint.contains("local/tools is the read-only store tools, installed from its lockfile"),
            "{hint}"
        );
        assert!(!hint.contains("is blocked"), "{hint}");
    } else {
        assert!(hint.contains(&blocked), "{hint}");
        assert!(!hint.contains("mounts it at vendor/deps"), "{hint}");

        let inspect = run(reef(&daemon), &["-o", "text", "ws", "inspect", id]).await;
        assert!(
            stdout(&inspect).contains(&format!(
                "deps at vendor/deps (not mounted, built, blocked by {blocking})"
            )),
            "{}",
            stdout(&inspect)
        );
    }
}

/// #639: once a build exists for trunk's lockfile, a create and `ws run` on
/// trunk still succeed when the tree puts a file at a store's mount path's
/// ancestor, leaving the store out; the hint names the move that mounts it
/// once the file is removed, and that move mounts it.
#[tokio::test(flavor = "multi_thread")]
async fn create_skips_a_built_store_its_tree_blocks() {
    let (daemon, repo) = with_repo().await;
    let spec =
        store_spec("mkdir -p \"$REEF_STORE_DIR\" && cp deps.lock \"$REEF_STORE_DIR/manifest\"");
    commit_at_root(
        &repo.root,
        &[
            ("reef.toml", &spec),
            ("deps.lock", "v1\n"),
            ("vendor", "not a directory\n"),
        ],
    )
    .await;

    // With no build yet, the create works and leaves the store out.
    let first = create(&daemon, &repo).await;
    assert_eq!(first["attention"], "store-missing", "{first}");
    let first_path = PathBuf::from(first["path"].as_str().unwrap());
    let change = first["change_id"].as_str().unwrap();

    // A change that removes the blocking file, with the same lockfile,
    // builds the store for trunk's lockfile too.
    std::fs::remove_file(first_path.join("vendor")).unwrap();
    json(
        &run(
            reef(&daemon),
            &["ws", "snapshot", first["id"].as_str().unwrap()],
        )
        .await,
    );
    json(
        &run(
            reef(&daemon),
            &[
                "store", "build", "deps", "--repo", &repo.id, "--rev", change,
            ],
        )
        .await,
    );

    // A create on trunk now leaves the blocked store out and succeeds.
    let output = run(reef(&daemon), &["ws", "create", "--repo", &repo.id]).await;
    output.clone().assert().success();
    let ws = json(&output);
    assert_eq!(ws["attention"], "store-missing", "{ws}");
    assert_eq!(ws["stores"], serde_json::json!([]), "{ws}");
    assert_eq!(ws["missing_stores"][0]["name"], "deps", "{ws}");
    assert_eq!(ws["missing_stores"][0]["built"], true, "{ws}");
    assert_eq!(ws["next"], serde_json::json!([]), "{ws}");
    let id = ws["id"].as_str().unwrap();
    let path = PathBuf::from(ws["path"].as_str().unwrap());
    let hint = format!(
        "Store deps has a build for this lockfile, but its mount path vendor/deps is blocked: a file or symlink is at or above it, or a directory is at it. Remove the blocking file or symlink, or the whole directory at vendor/deps (even when empty), then `reef ws move {id} --change @` mounts it."
    );
    assert_eq!(ws["hint"], hint.as_str(), "{ws}");
    let note = stderr(&output);
    assert!(note.contains(&format!("reef: {hint}")), "{note}");
    assert!(!note.contains("next: "), "no build is named: {note}");

    let ran = run(
        reef(&daemon),
        &["ws", "run", "--repo", &repo.id, "--", "true"],
    )
    .await;
    ran.clone().assert().success();

    // Follow the hint literally: remove the blocking file, then run the
    // move it names.
    std::fs::remove_file(path.join("vendor")).unwrap();
    let start = hint.find("`reef ").expect("a command") + 1;
    let end = start + hint[start..].find('`').expect("a closed command");
    let argv = &hint[start..end];
    assert_eq!(argv, format!("reef ws move {id} --change @"));
    let words: Vec<&str> = argv.split_whitespace().collect();
    let moved = json(&run(reef(&daemon), &words[1..]).await);
    assert_eq!(moved["attention"], Value::Null, "{moved}");
    assert_eq!(moved["stores"][0]["name"], "deps", "{moved}");
    assert_eq!(
        std::fs::read_to_string(path.join("vendor/deps/manifest")).unwrap(),
        "v1\n",
        "the store is mounted"
    );
}

/// #639 review 1: a tracked directory at the store's mount path blocks a
/// built store's mount, and the hint says to remove the whole directory
/// (even when empty); following it mounts the store.
#[tokio::test(flavor = "multi_thread")]
async fn create_skips_a_built_store_when_a_tracked_directory_is_at_its_mount_path() {
    let (daemon, repo) = with_repo().await;
    let spec =
        store_spec("mkdir -p \"$REEF_STORE_DIR\" && cp deps.lock \"$REEF_STORE_DIR/manifest\"");
    std::fs::create_dir_all(repo.root.join("vendor/deps")).unwrap();
    commit_at_root(
        &repo.root,
        &[
            ("reef.toml", &spec),
            ("deps.lock", "v1\n"),
            ("vendor/deps/a", "tracked\n"),
        ],
    )
    .await;

    // With no build, the create works and leaves the store out.
    let first = create(&daemon, &repo).await;
    assert_eq!(first["attention"], "store-missing", "{first}");
    let first_path = PathBuf::from(first["path"].as_str().unwrap());
    let change = first["change_id"].as_str().unwrap();

    // A change without the directory builds the store for the same lockfile.
    std::fs::remove_file(first_path.join("vendor/deps/a")).unwrap();
    json(
        &run(
            reef(&daemon),
            &["ws", "snapshot", first["id"].as_str().unwrap()],
        )
        .await,
    );
    json(
        &run(
            reef(&daemon),
            &[
                "store", "build", "deps", "--repo", &repo.id, "--rev", change,
            ],
        )
        .await,
    );

    // The create on trunk leaves the blocked store out and says to remove
    // the whole directory at the mount path.
    let ws = create(&daemon, &repo).await;
    assert_eq!(ws["attention"], "store-missing", "{ws}");
    assert_eq!(ws["stores"], serde_json::json!([]), "{ws}");
    assert_eq!(ws["missing_stores"][0]["built"], true, "{ws}");
    let id = ws["id"].as_str().unwrap();
    let path = PathBuf::from(ws["path"].as_str().unwrap());
    let hint = format!(
        "Store deps has a build for this lockfile, but its mount path vendor/deps is blocked: a file or symlink is at or above it, or a directory is at it. Remove the blocking file or symlink, or the whole directory at vendor/deps (even when empty), then `reef ws move {id} --change @` mounts it."
    );
    assert_eq!(ws["hint"], hint.as_str(), "{ws}");

    // Follow the hint literally: remove the whole directory, then run the
    // move it names.
    assert!(path.join("vendor/deps/a").is_file());
    std::fs::remove_dir_all(path.join("vendor/deps")).unwrap();
    let start = hint.find("`reef ").expect("a command") + 1;
    let end = start + hint[start..].find('`').expect("a closed command");
    let argv = &hint[start..end];
    assert_eq!(argv, format!("reef ws move {id} --change @"));
    let words: Vec<&str> = argv.split_whitespace().collect();
    let moved = json(&run(reef(&daemon), &words[1..]).await);
    assert_eq!(moved["attention"], Value::Null, "{moved}");
    assert_eq!(moved["stores"][0]["name"], "deps", "{moved}");
    assert_eq!(
        std::fs::read_to_string(path.join("vendor/deps/manifest")).unwrap(),
        "v1\n",
        "the store is mounted"
    );
}

/// #639 review 2: a create that left out an unbuilt store and a built store
/// its tree blocks gives an ordered hint with an empty `next`; following it
/// literally mounts both stores.
#[tokio::test(flavor = "multi_thread")]
async fn create_skips_mixed_stores_and_the_hint_mounts_both() {
    let (daemon, repo) = with_repo().await;
    let spec = "[[store]]\nname = \"deps\"\nlockfile = \"deps.lock\"\nmount = \"vendor/deps\"\nbuild = [\"sh\", \"-c\", \"mkdir -p \\\"$REEF_STORE_DIR\\\" && cp deps.lock \\\"$REEF_STORE_DIR/manifest\\\"\"]\n\n[[store]]\nname = \"tools\"\nlockfile = \"tools.lock\"\nmount = \"local/tools\"\nbuild = [\"sh\", \"-c\", \"mkdir -p \\\"$REEF_STORE_DIR\\\" && cp tools.lock \\\"$REEF_STORE_DIR/manifest\\\"\"]\n";
    commit_at_root(
        &repo.root,
        &[
            ("reef.toml", spec),
            ("deps.lock", "v1\n"),
            ("tools.lock", "t1\n"),
            ("vendor", "not a directory\n"),
        ],
    )
    .await;

    // With no builds yet, a create works; build deps from a change without
    // the blocking file, leaving tools unbuilt.
    let first = create(&daemon, &repo).await;
    assert_eq!(first["attention"], "store-missing", "{first}");
    let first_path = PathBuf::from(first["path"].as_str().unwrap());
    let first_change = first["change_id"].as_str().unwrap();
    std::fs::remove_file(first_path.join("vendor")).unwrap();
    json(
        &run(
            reef(&daemon),
            &["ws", "snapshot", first["id"].as_str().unwrap()],
        )
        .await,
    );
    json(
        &run(
            reef(&daemon),
            &[
                "store",
                "build",
                "deps",
                "--repo",
                &repo.id,
                "--rev",
                first_change,
            ],
        )
        .await,
    );

    // The create on trunk left out both: deps is blocked, tools has no build.
    let ws = create(&daemon, &repo).await;
    assert_eq!(ws["attention"], "store-missing", "{ws}");
    assert_eq!(ws["stores"], serde_json::json!([]), "{ws}");
    assert_eq!(ws["next"], serde_json::json!([]), "{ws}");
    let id = ws["id"].as_str().unwrap();
    let change = ws["change_id"].as_str().unwrap();
    let path = PathBuf::from(ws["path"].as_str().unwrap());
    let missing = ws["missing_stores"].as_array().unwrap();
    let store = |name: &str| {
        missing
            .iter()
            .find(|store| store["name"] == name)
            .unwrap_or_else(|| panic!("{name} is missing from {missing:?}"))
    };
    assert_eq!(store("deps")["built"], true, "{ws}");
    assert_eq!(store("tools")["built"], false, "{ws}");
    let hint = format!(
        "Store deps has a build for this lockfile, but its mount path vendor/deps is blocked: a file or symlink is at or above it, or a directory is at it. Remove the blocking file or symlink, or the whole directory at vendor/deps (even when empty). Then run `reef ws snapshot {id}`, then `reef store build tools --repo {} --rev {change}`, then `reef ws move {id} --change @`, which mounts them all.",
        repo.id,
    );
    assert_eq!(ws["hint"], hint.as_str(), "{ws}");

    // Follow the hint literally: remove the blocking file, then run the
    // commands it names in order.
    std::fs::remove_file(path.join("vendor")).unwrap();
    let commands: Vec<&str> = hint
        .split('`')
        .skip(1)
        .step_by(2)
        .filter(|part| part.starts_with("reef "))
        .collect();
    let expected = [
        format!("reef ws snapshot {id}"),
        format!("reef store build tools --repo {} --rev {change}", repo.id),
        format!("reef ws move {id} --change @"),
    ];
    assert_eq!(commands, expected, "{hint}");
    for command in &commands {
        let words: Vec<&str> = command.split_whitespace().skip(1).collect();
        json(&run(reef(&daemon), &words).await);
    }
    let after = json(&run(reef(&daemon), &["ws", "inspect", id]).await);
    assert_eq!(after["attention"], Value::Null, "{after}");
    let mut names: Vec<&str> = after["stores"]
        .as_array()
        .unwrap()
        .iter()
        .map(|store| store["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["deps", "tools"], "{after}");
    assert_eq!(
        std::fs::read_to_string(path.join("vendor/deps/manifest")).unwrap(),
        "v1\n"
    );
    assert_eq!(
        std::fs::read_to_string(path.join("local/tools/manifest")).unwrap(),
        "t1\n"
    );
}

/// #629: an unbuilt store whose mount has a tracked blocking file never
/// makes its build `next`; the hint names the blocking path and the steps
/// that work once it is gone, and following them literally leaves the
/// store built and mounted.
#[tokio::test(flavor = "multi_thread")]
async fn here_blocked_unbuilt_store_advises_a_build_that_works_after_removal() {
    let (daemon, repo) = with_repo().await;
    let spec = store_spec("mkdir -p \"$REEF_STORE_DIR\"");
    commit_at_root(
        &repo.root,
        &[
            ("reef.toml", &spec),
            ("deps.lock", "v1\n"),
            ("vendor", "not a directory\n"),
        ],
    )
    .await;

    let ws = json(&run(reef(&daemon), &["ws", "create", "--repo", &repo.id]).await);
    assert_eq!(ws["attention"], "store-missing");
    let id = ws["id"].as_str().unwrap();
    let change_id = ws["change_id"].as_str().unwrap();
    let path = PathBuf::from(ws["path"].as_str().unwrap());
    let blocking = path.join("vendor").display().to_string();
    let blocked = format!(
        "{blocking} is a file or a symlink, not a directory, and blocks the mount vendor/deps of store deps, which has no build for this lockfile. Move or remove {blocking} (if the repository tracks it, your change will delete it), then run `reef ws snapshot`, `reef store build deps --repo {} --rev {change_id}`, and `reef ws move {id} --change @`.",
        repo.id
    );

    let here = json(&run(reef_at(&daemon, &path), &["-o", "json", "here"]).await);
    let overlay = is_overlay(&here);
    let hint = here["hint"].as_str().unwrap();
    assert_eq!(
        here["next"],
        serde_json::json!(["reef", "ws", "release", id]),
        "{here}"
    );
    if overlay {
        let note = format!(
            "On {}, the move also deletes ignored files (build output, .env): copy out what you need first.",
            here["backend"].as_str().unwrap()
        );
        assert!(hint.ends_with(&format!("{blocked} {note}")), "{hint}");
    } else {
        assert!(hint.ends_with(&blocked), "{hint}");
    }

    let commands: Vec<&str> = hint
        .split('`')
        .skip(1)
        .step_by(2)
        .filter(|part| part.starts_with("reef "))
        .collect();
    assert_eq!(
        commands,
        [
            "reef ws snapshot".to_owned(),
            format!("reef store build deps --repo {} --rev {change_id}", repo.id),
            format!("reef ws move {id} --change @"),
        ],
        "{hint}"
    );
    std::fs::remove_file(path.join("vendor")).unwrap();
    for command in commands {
        let argv: Vec<&str> = command.split_whitespace().skip(1).collect();
        json(&run(reef_at(&daemon, &path), &argv).await);
    }

    let here = json(&run(reef_at(&daemon, &path), &["-o", "json", "here"]).await);
    assert!(here.get("missing_stores").is_none(), "{here}");
    assert!(
        here["stores"].as_array().unwrap().iter().any(|store| {
            store["name"] == "deps" && store["mount"] == "vendor/deps" && store["verified"] == true
        }),
        "{here}"
    );
    assert!(path.join("vendor/deps").is_dir(), "{here}");
    let hint = here["hint"].as_str().unwrap();
    assert!(!hint.contains("No build of store"), "{hint}");
    assert!(!hint.contains("is blocked"), "{hint}");
    assert!(!hint.contains("reef store build"), "{hint}");
}

/// #629 review: with `deps` unbuilt and blocked by a tracked file beside
/// `tools` built and mountable, `next` is a move with
/// `--skip-missing-stores`; following it mounts `tools`, and the next
/// `reef here` gives the step's own command instead of looping on a move
/// the daemon refuses.
#[tokio::test(flavor = "multi_thread")]
#[expect(
    clippy::too_many_lines,
    reason = "one setup and a loop; overlay runs the hint's move in round 1"
)]
async fn here_blocked_unbuilt_beside_built_mounts_and_stops() {
    let (daemon, repo) = with_repo().await;
    let spec = "[[store]]\nname = \"deps\"\nlockfile = \"deps.lock\"\nmount = \"vendor/deps\"\nbuild = [\"sh\", \"-c\", \"mkdir -p \\\"$REEF_STORE_DIR\\\"\"]\n\n[[store]]\nname = \"tools\"\nlockfile = \"tools.lock\"\nmount = \"local/tools\"\nbuild = [\"sh\", \"-c\", \"mkdir -p \\\"$REEF_STORE_DIR\\\"\"]\n";
    commit_at_root(
        &repo.root,
        &[
            ("reef.toml", spec),
            ("deps.lock", "v1\n"),
            ("tools.lock", "v1\n"),
            ("vendor", "not a directory\n"),
        ],
    )
    .await;

    let ws = json(&run(reef(&daemon), &["ws", "create", "--repo", &repo.id]).await);
    assert_eq!(ws["attention"], "store-missing");
    let id = ws["id"].as_str().unwrap();
    let change_id = ws["change_id"].as_str().unwrap();
    let path = PathBuf::from(ws["path"].as_str().unwrap());
    json(
        &run(
            reef(&daemon),
            &["store", "build", "tools", "--repo", &repo.id],
        )
        .await,
    );
    let blocking = path.join("vendor").display().to_string();
    let blocked = format!(
        "{blocking} is a file or a symlink, not a directory, and blocks the mount vendor/deps of store deps, which has no build for this lockfile. Move or remove {blocking} (if the repository tracks it, your change will delete it), then run `reef ws snapshot`, `reef store build deps --repo {} --rev {change_id}`, and `reef ws move {id} --change @`.",
        repo.id
    );

    let mut rounds = 0;
    let mut final_here = Value::Null;
    let mut overlay = false;
    loop {
        rounds += 1;
        assert!(
            rounds <= 3,
            "reef here still gives a move after {rounds} rounds: {final_here}"
        );
        let here = json(&run(reef_at(&daemon, &path), &["-o", "json", "here"]).await);
        let hint = here["hint"].as_str().unwrap();
        let next: Vec<String> = here["next"]
            .as_array()
            .unwrap()
            .iter()
            .map(|word| word.as_str().unwrap().to_owned())
            .collect();
        let next_refs: Vec<&str> = next.iter().map(String::as_str).collect();
        if rounds == 1 {
            if is_overlay(&here) {
                overlay = true;
                assert_eq!(next_refs, ["reef", "ws", "release", id], "{here}");
                assert!(
                    hint.contains("the move also deletes ignored files"),
                    "{hint}"
                );
            } else {
                assert_eq!(
                    next_refs,
                    [
                        "reef",
                        "ws",
                        "move",
                        id,
                        "--change",
                        "@",
                        "--skip-missing-stores"
                    ],
                    "{here}"
                );
            }
            assert!(
                hint.contains(&format!(
                    "Store tools now has a build for this lockfile; `reef ws move {id} --change @ --skip-missing-stores` mounts it at local/tools."
                )),
                "{hint}"
            );
            assert!(hint.contains(&blocked), "{hint}");
            if overlay {
                // The step's `next` releases; follow the move the hint names.
                json(
                    &run(
                        reef_at(&daemon, &path),
                        &["ws", "move", id, "--change", "@", "--skip-missing-stores"],
                    )
                    .await,
                );
                continue;
            }
        }
        if next_refs == ["reef", "ws", "release", id] {
            final_here = here;
            break;
        }
        json(&run(reef_at(&daemon, &path), &words(&next[1..])).await);
    }
    assert_eq!(rounds, 2, "{final_here}");
    let here = final_here;
    assert_eq!(
        here["next"],
        serde_json::json!(["reef", "ws", "release", id]),
        "{here}"
    );
    assert!(
        here["stores"].as_array().unwrap().iter().any(|store| {
            store["name"] == "tools" && store["mount"] == "local/tools" && store["verified"] == true
        }),
        "{here}"
    );
    assert!(path.join("local/tools").is_dir(), "{here}");
    let missing = here["missing_stores"].as_array().unwrap();
    assert_eq!(missing.len(), 1, "{here}");
    assert_eq!(missing[0]["name"], "deps", "{here}");
    assert_eq!(missing[0]["built"], false, "{here}");
    let hint = here["hint"].as_str().unwrap();
    assert!(hint.contains(&blocked), "{hint}");
}

/// #629 review 3: an unblocked unbuilt store (`tools`) beside a blocked
/// built store (`deps`, with tracked `vendor`) has no build `next`; the
/// sentence names the blocking path and removal first, then the snapshot,
/// build-from-change and move that mount both stores without naming either
/// as missing.
#[tokio::test(flavor = "multi_thread")]
#[expect(clippy::too_many_lines, reason = "one sentence followed end to end")]
async fn here_unblocked_unbuilt_beside_blocked_built_follows_the_sentence() {
    let (daemon, repo) = with_repo().await;
    let spec = "[[store]]\nname = \"deps\"\nlockfile = \"deps.lock\"\nmount = \"vendor/deps\"\nbuild = [\"sh\", \"-c\", \"mkdir -p \\\"$REEF_STORE_DIR\\\"\"]\n\n[[store]]\nname = \"tools\"\nlockfile = \"tools.lock\"\nmount = \"local/tools\"\nbuild = [\"sh\", \"-c\", \"mkdir -p \\\"$REEF_STORE_DIR\\\"\"]\n";
    commit_at_root(
        &repo.root,
        &[
            ("reef.toml", spec),
            ("deps.lock", "v1\n"),
            ("tools.lock", "t1\n"),
            ("vendor", "not a directory\n"),
        ],
    )
    .await;

    // Build deps first: a helper workspace removes the tracked blocker and
    // builds deps for the lockfile, since a store build's scratch workspace
    // still refuses its own blocked store.
    let helper = json(&run(reef(&daemon), &["ws", "create", "--repo", &repo.id]).await);
    let helper_id = helper["id"].as_str().unwrap();
    let helper_change = helper["change_id"].as_str().unwrap();
    let helper_path = PathBuf::from(helper["path"].as_str().unwrap());
    std::fs::remove_file(helper_path.join("vendor")).unwrap();
    json(&run(reef(&daemon), &["ws", "snapshot", helper_id]).await);
    json(
        &run(
            reef(&daemon),
            &[
                "store",
                "build",
                "deps",
                "--repo",
                &repo.id,
                "--rev",
                helper_change,
            ],
        )
        .await,
    );
    json(&run(reef(&daemon), &["ws", "release", helper_id]).await);

    // Create the workspace after deps is built: the create leaves out the
    // blocked built store and marks it missing, beside unbuilt tools.
    let ws = json(&run(reef(&daemon), &["ws", "create", "--repo", &repo.id]).await);
    assert_eq!(ws["attention"], "store-missing");
    assert_eq!(ws["stores"], serde_json::json!([]), "{ws}");
    let missing = ws["missing_stores"].as_array().unwrap();
    let deps = missing
        .iter()
        .find(|store| store["name"] == "deps")
        .unwrap_or_else(|| panic!("{ws}"));
    assert_eq!(deps["built"], true, "{ws}");
    let tools = missing
        .iter()
        .find(|store| store["name"] == "tools")
        .unwrap_or_else(|| panic!("{ws}"));
    assert_eq!(tools["built"], false, "{ws}");
    let id = ws["id"].as_str().unwrap();
    let change_id = ws["change_id"].as_str().unwrap();
    let path = PathBuf::from(ws["path"].as_str().unwrap());

    let blocking = path.join("vendor").display().to_string();
    let sentence = format!(
        "Store deps now has a build for this lockfile, but its mount vendor/deps is blocked: {blocking} is a file or a symlink, not a directory. Move or remove {blocking}. Then run `reef ws snapshot`, then `reef store build tools --repo {} --rev {change_id}`, then `reef ws move {id} --change @`, which mounts them all.",
        repo.id
    );
    let here = json(&run(reef_at(&daemon, &path), &["-o", "json", "here"]).await);
    let overlay = is_overlay(&here);
    let hint = here["hint"].as_str().unwrap();
    assert_eq!(
        here["next"],
        serde_json::json!(["reef", "ws", "release", id]),
        "{here}"
    );
    if overlay {
        let note = format!(
            "On {}, the move also deletes ignored files (build output, .env): copy out what you need first.",
            here["backend"].as_str().unwrap()
        );
        assert!(hint.ends_with(&format!("{sentence} {note}")), "{hint}");
    } else {
        assert!(hint.ends_with(&sentence), "{hint}");
    }

    let commands: Vec<&str> = hint
        .split('`')
        .skip(1)
        .step_by(2)
        .filter(|part| part.starts_with("reef "))
        .collect();
    assert_eq!(
        commands,
        [
            "reef ws snapshot".to_owned(),
            format!(
                "reef store build tools --repo {} --rev {change_id}",
                repo.id
            ),
            format!("reef ws move {id} --change @"),
        ],
        "{hint}"
    );
    std::fs::remove_file(path.join("vendor")).unwrap();
    for command in commands {
        let argv: Vec<&str> = command.split_whitespace().skip(1).collect();
        json(&run(reef_at(&daemon, &path), &argv).await);
    }

    let here = json(&run(reef_at(&daemon, &path), &["-o", "json", "here"]).await);
    assert!(here.get("missing_stores").is_none(), "{here}");
    assert_eq!(here["attention"], Value::Null, "{here}");
    let stores = here["stores"].as_array().unwrap();
    for (name, mount) in [("deps", "vendor/deps"), ("tools", "local/tools")] {
        assert!(
            stores.iter().any(|store| {
                store["name"] == name && store["mount"] == mount && store["verified"] == true
            }),
            "{name}: {here}"
        );
        assert!(path.join(mount).is_dir(), "{name}: {here}");
    }
    let hint = here["hint"].as_str().unwrap();
    assert!(!hint.contains("No build of store"), "{hint}");
    assert!(!hint.contains("is blocked"), "{hint}");
    assert!(!hint.contains("reef store build"), "{hint}");
    assert!(!hint.contains("which mounts them all"), "{hint}");
}

/// #634: a rebase that leaves a mounted store's lockfile conflicted marks
/// the workspace `store-hash-mismatch`; `reef here` still gives the
/// conflict advice first, with `next` the conflict show and a sentence
/// naming the store.
#[tokio::test(flavor = "multi_thread")]
async fn here_gives_the_conflict_advice_before_a_store_mismatch() {
    let (daemon, repo) = with_repo().await;
    let spec = store_spec("mkdir -p \"$REEF_STORE_DIR\"");
    commit_at_root(&repo.root, &[("reef.toml", &spec), ("deps.lock", "v1\n")]).await;
    json(
        &run(
            reef(&daemon),
            &["store", "build", "deps", "--repo", &repo.id],
        )
        .await,
    );

    let ws = json(&run(reef(&daemon), &["ws", "create", "--repo", &repo.id]).await);
    let id = ws["id"].as_str().unwrap();
    let path = PathBuf::from(ws["path"].as_str().unwrap());
    assert_eq!(ws["stores"][0]["name"], "deps", "{ws}");
    assert_eq!(ws["stores"][0]["verified"], true, "{ws}");

    // The workspace's lockfile changes, and trunk's changes differently.
    std::fs::write(path.join("deps.lock"), "v2\n").unwrap();
    json(&run(reef(&daemon), &["ws", "snapshot", id]).await);
    common::land(&repo.root, &[("deps.lock", "trunk\n")]);
    json(
        &run(
            reef_at(&daemon, &path),
            &["rebase", "--no-fetch", "-o", "json"],
        )
        .await,
    );

    let here = json(&run(reef_at(&daemon, &path), &["-o", "json", "here"]).await);
    assert_eq!(here["attention"], "store-hash-mismatch", "{here}");
    assert_eq!(here["step"], "resolve", "{here}");
    assert_eq!(
        here["next"],
        serde_json::json!(["reef", "conflict", "show", "--hunks"]),
        "{here}"
    );
    let hint = here["hint"].as_str().unwrap();
    assert!(
        hint.starts_with(
            "Its change has conflicts in 1 file; `reef conflict show --hunks` shows each side"
        ),
        "{hint}"
    );
    assert!(
        hint.contains(
            "The lockfile no longer matches mounted store deps; `reef here` gives its next step once the conflict is resolved."
        ),
        "{hint}"
    );
}

/// #632/#634: after the lockfile was rebuilt and its store remounted, a
/// rebase that conflicts on it still gives the conflict advice and names
/// the store; resolving it to the mounted store's lockfile clears the mark.
#[tokio::test(flavor = "multi_thread")]
async fn here_gives_conflict_advice_after_a_rebuilt_store_is_remounted() {
    let (daemon, repo) = with_repo().await;
    let spec = store_spec("mkdir -p \"$REEF_STORE_DIR\"");
    commit_at_root(&repo.root, &[("reef.toml", &spec), ("deps.lock", "v1\n")]).await;
    json(
        &run(
            reef(&daemon),
            &["store", "build", "deps", "--repo", &repo.id],
        )
        .await,
    );
    let ws = json(&run(reef(&daemon), &["ws", "create", "--repo", &repo.id]).await);
    let id = ws["id"].as_str().unwrap();
    let change_id = ws["change_id"].as_str().unwrap();
    let path = PathBuf::from(ws["path"].as_str().unwrap());
    assert_eq!(ws["stores"][0]["verified"], true, "{ws}");

    // Edit the lockfile, rebuild and remount the store for it: verified
    // with no mark.
    std::fs::write(path.join("deps.lock"), "v2\n").unwrap();
    json(&run(reef(&daemon), &["ws", "snapshot", id]).await);
    json(
        &run(
            reef(&daemon),
            &[
                "store", "build", "deps", "--repo", &repo.id, "--rev", change_id,
            ],
        )
        .await,
    );
    json(&run(reef(&daemon), &["ws", "move", id, "--change", "@"]).await);
    let here = json(&run(reef_at(&daemon, &path), &["-o", "json", "here"]).await);
    assert_eq!(here["attention"], Value::Null, "{here}");
    assert_eq!(here["stores"][0]["verified"], true, "{here}");

    // Trunk's lockfile changes differently, so the rebase conflicts on it.
    common::land(&repo.root, &[("deps.lock", "trunk\n")]);
    json(
        &run(
            reef_at(&daemon, &path),
            &["rebase", "--no-fetch", "-o", "json"],
        )
        .await,
    );
    let here = json(&run(reef_at(&daemon, &path), &["-o", "json", "here"]).await);
    assert_eq!(here["attention"], "store-hash-mismatch", "{here}");
    assert_eq!(here["step"], "resolve", "{here}");
    assert_eq!(
        here["next"],
        serde_json::json!(["reef", "conflict", "show", "--hunks"]),
        "{here}"
    );
    let hint = here["hint"].as_str().unwrap();
    assert!(
        hint.starts_with("Its change has conflicts in 1 file; `reef conflict show --hunks`"),
        "{hint}"
    );
    assert!(
        hint.contains(
            "The lockfile no longer matches mounted store deps; `reef here` gives its next step once the conflict is resolved."
        ),
        "{hint}"
    );

    // Resolving the conflict to the mounted store's lockfile clears the mark.
    std::fs::write(path.join("deps.lock"), "v2\n").unwrap();
    json(&run(reef(&daemon), &["ws", "snapshot", id]).await);
    let here = json(&run(reef_at(&daemon, &path), &["-o", "json", "here"]).await);
    assert_eq!(here["attention"], Value::Null, "{here}");
    assert_eq!(here["stores"][0]["verified"], true, "{here}");
    assert!(
        !here["hint"].as_str().unwrap().contains("no longer matches"),
        "{here}"
    );
}

/// #646: editing a mounted store's lockfile marks the workspace
/// `store-hash-mismatch` at `describe`; `reef here` makes the move that
/// remounts it `next` and names the build the move asks for if the new
/// lockfile has no build yet. Following only `next` (and the build the
/// move's refusal names) reaches a workspace with no mark.
#[tokio::test(flavor = "multi_thread")]
async fn here_advises_the_build_and_move_for_a_store_mismatch() {
    let (daemon, repo) = with_repo().await;
    let spec = store_spec("mkdir -p \"$REEF_STORE_DIR\"");
    commit_at_root(&repo.root, &[("reef.toml", &spec), ("deps.lock", "v1\n")]).await;
    json(
        &run(
            reef(&daemon),
            &["store", "build", "deps", "--repo", &repo.id],
        )
        .await,
    );

    let ws = json(&run(reef(&daemon), &["ws", "create", "--repo", &repo.id]).await);
    let id = ws["id"].as_str().unwrap();
    let path = PathBuf::from(ws["path"].as_str().unwrap());
    assert_eq!(ws["stores"][0]["verified"], true, "{ws}");

    std::fs::write(path.join("deps.lock"), "v2\n").unwrap();
    json(&run(reef(&daemon), &["ws", "snapshot", id]).await);
    let first = json(&run(reef_at(&daemon, &path), &["-o", "json", "here"]).await);
    assert_eq!(first["attention"], "store-hash-mismatch", "{first}");
    assert_eq!(first["step"], "describe", "{first}");

    let (asked, here, rounds) = follow_store_advice(&daemon, &path).await;
    assert_eq!(
        here["attention"],
        Value::Null,
        "still blocked after {rounds} rounds: {here}"
    );
    assert!(
        here["stores"]
            .as_array()
            .unwrap()
            .iter()
            .all(|store| store["verified"] == true),
        "{here}"
    );
    assert!(
        !here["hint"].as_str().unwrap().contains("no longer matches"),
        "{here}"
    );

    let commit = first["commit_id"].as_str().unwrap();
    let build_text = format!("reef store build deps --repo {} --rev {commit}", repo.id);
    let build = serde_json::json!([
        "reef",
        "store",
        "build",
        "deps",
        "--repo",
        repo.id.as_str(),
        "--rev",
        commit
    ]);
    assert_eq!(asked, vec![build], "{asked:?}");
    assert_store_advice(
        &first,
        &format!(
            "The lockfile no longer matches mounted store deps; `reef ws move {id} --change @` remounts it, and if its new lockfile has no build yet, the move names `{build_text}`."
        ),
    );
}

/// #646: with two mismatched stores, following only `next` (the move) and
/// the build each refusal names visits both builds in the hint's order and
/// remounts both stores, leaving a workspace with no mark.
#[tokio::test(flavor = "multi_thread")]
async fn here_follows_next_to_clean_for_two_mismatched_stores() {
    let (daemon, repo) = with_repo().await;
    let spec = format!(
        "{}[[store]]\nname = \"tools\"\nlockfile = \"tools.lock\"\nmount = \"vendor/tools\"\nbuild = [\"sh\", \"-c\", \"mkdir -p \\\"$REEF_STORE_DIR\\\"\"]\n",
        store_spec("mkdir -p \"$REEF_STORE_DIR\"")
    );
    commit_at_root(
        &repo.root,
        &[
            ("reef.toml", &spec),
            ("deps.lock", "v1\n"),
            ("tools.lock", "t1\n"),
        ],
    )
    .await;
    for store in ["deps", "tools"] {
        json(
            &run(
                reef(&daemon),
                &["store", "build", store, "--repo", &repo.id],
            )
            .await,
        );
    }

    let ws = json(&run(reef(&daemon), &["ws", "create", "--repo", &repo.id]).await);
    let id = ws["id"].as_str().unwrap();
    let path = PathBuf::from(ws["path"].as_str().unwrap());
    let stores = ws["stores"].as_array().unwrap();
    assert_eq!(stores.len(), 2, "{ws}");
    assert!(stores.iter().all(|store| store["verified"] == true), "{ws}");

    std::fs::write(path.join("deps.lock"), "v2\n").unwrap();
    std::fs::write(path.join("tools.lock"), "t2\n").unwrap();
    json(&run(reef(&daemon), &["ws", "snapshot", id]).await);
    let first = json(&run(reef_at(&daemon, &path), &["-o", "json", "here"]).await);
    assert_eq!(first["attention"], "store-hash-mismatch", "{first}");
    assert_eq!(first["step"], "describe", "{first}");
    assert!(
        first["stores"]
            .as_array()
            .unwrap()
            .iter()
            .all(|store| store["verified"] == false),
        "{first}"
    );

    let (asked, here, rounds) = follow_store_advice(&daemon, &path).await;
    assert_eq!(
        here["attention"],
        Value::Null,
        "still blocked after {rounds} rounds: {here}"
    );
    let stores = here["stores"].as_array().unwrap();
    assert_eq!(stores.len(), 2, "{here}");
    assert!(
        stores.iter().all(|store| store["verified"] == true),
        "{here}"
    );
    assert!(
        !here["hint"].as_str().unwrap().contains("no longer matches"),
        "{here}"
    );

    let commit = first["commit_id"].as_str().unwrap();
    let build = |name: &str| {
        serde_json::json!([
            "reef",
            "store",
            "build",
            name,
            "--repo",
            repo.id.as_str(),
            "--rev",
            commit
        ])
    };
    assert_eq!(asked, vec![build("deps"), build("tools")], "{asked:?}");
    assert_store_advice(
        &first,
        &format!(
            "The lockfiles no longer match mounted stores deps, tools; `reef ws move {id} --change @` remounts them, and if a store has no build for its new lockfile yet, the move names `reef store build deps --repo {} --rev {commit}` for deps, then `reef store build tools --repo {} --rev {commit}` for tools.",
            repo.id, repo.id
        ),
    );
}

/// #652: a workspace in its lease grace whose only block is a store
/// mismatch renews first. Following `next` alone renews once, then runs the
/// move (and the build its refusal names), and reaches a workspace with no
/// mark; it never reaches `ws inspect` and converges in a bounded number of
/// steps. The test moves the expiry into the past itself and gives the lease
/// an hour, so no step races a lapse (#706).
#[tokio::test(flavor = "multi_thread")]
#[expect(
    clippy::too_many_lines,
    reason = "one setup and next-only follower followed end to end"
)]
async fn here_renews_first_for_a_store_mismatch_in_grace() {
    let (daemon, repo) = TestDaemon::with_synthetic_repo_and(Preset::Small, |config| {
        config.file.workspace.backend =
            reef_daemon::backend::BackendChoice::Named(reef_daemon::backend::BackendKind::Copy);
        config.file.lease.grace = Duration::from_hours(1);
    })
    .await;
    let spec = store_spec("mkdir -p \"$REEF_STORE_DIR\"");
    commit_at_root(&repo.root, &[("reef.toml", &spec), ("deps.lock", "v1\n")]).await;
    json(
        &run(
            reef(&daemon),
            &["store", "build", "deps", "--repo", &repo.id],
        )
        .await,
    );

    let ws = json(
        &run(
            reef(&daemon),
            &[
                "ws",
                "create",
                "--repo",
                &repo.id,
                "--lease",
                "1h",
                "--hold-while",
                "none",
            ],
        )
        .await,
    );
    let id = ws["id"].as_str().unwrap().to_owned();
    let path = PathBuf::from(ws["path"].as_str().unwrap());
    assert_eq!(ws["stores"][0]["verified"], true, "{ws}");
    assert_eq!(ws["lease"]["length_ms"], 3_600_000, "{ws}");
    assert_eq!(ws["lease"]["grace_ms"], 3_600_000, "{ws}");

    std::fs::write(path.join("deps.lock"), "v2\n").unwrap();
    json(&run(reef(&daemon), &["ws", "snapshot", &id]).await);

    let db = &daemon.handle.state().db;
    let lease = db.active_lease(id.parse().unwrap()).unwrap().unwrap();
    let lapsed = Timestamp(Timestamp::now().0 - 1_000);
    db.touch_lease(lease.id, lease.last_heartbeat_at, lapsed)
        .unwrap();
    let first = json(&run(reef_at(&daemon, &path), &["-o", "json", "here"]).await);
    assert_eq!(first["lease"]["state"], "in_grace", "{first}");
    assert_eq!(first["attention"], "store-hash-mismatch", "{first}");
    assert_eq!(
        first["next"],
        serde_json::json!(["reef", "ws", "renew", id]),
        "{first}"
    );
    let hint = first["hint"].as_str().unwrap();
    assert!(
        hint.starts_with(
            "Its lease ran out; renew it to keep working here, or release it. It is reclaimed when the grace period ends. The lockfile no longer matches mounted store deps; `reef here` gives the move that remounts it once the lease is renewed."
        ),
        "{hint}"
    );
    assert!(!hint.contains("ws inspect"), "{hint}");

    let mut here = first;
    let mut followed: Vec<String> = Vec::new();
    let mut builds = 0;
    for _ in 0..12 {
        if here["attention"] == Value::Null
            && here["stores"]
                .as_array()
                .unwrap()
                .iter()
                .all(|store| store["verified"] == true)
        {
            break;
        }
        let next = next_args(&here["next"]);
        assert!(next.len() >= 3, "{here}");
        assert_ne!(next[..2], ["ws", "inspect"], "{here}");
        followed.push(format!("reef {}", next.join(" ")));
        let output = run(reef(&daemon), &cmd_args(&next)).await;
        if !output.status.success() {
            failed(&output, 6, "unavailable");
            let error: Value = serde_json::from_str(&stdout(&output)).unwrap();
            let build_next = error["error"]["next"].clone();
            assert!(!build_next.is_null(), "{error}");
            builds += 1;
            let build = next_args(&build_next);
            assert_eq!(build[..2], ["store", "build"], "{error}");
            json(&run(reef(&daemon), &cmd_args(&build)).await);
        }
        here = json(&run(reef_at(&daemon, &path), &["-o", "json", "here"]).await);
    }
    assert_eq!(
        here["attention"],
        Value::Null,
        "still blocked: {here}; followed {followed:?}"
    );
    assert!(
        here["stores"]
            .as_array()
            .unwrap()
            .iter()
            .all(|store| store["verified"] == true),
        "{here}"
    );
    assert_eq!(builds, 1, "{followed:?}");
    assert_eq!(followed[0], format!("reef ws renew {id}"), "{followed:?}");
    assert_eq!(
        followed
            .iter()
            .filter(|command| command.starts_with(&format!("reef ws renew {id}")))
            .count(),
        1,
        "{followed:?}"
    );
    assert!(
        followed
            .iter()
            .any(|command| command.starts_with(&format!("reef ws move {id} --change @"))),
        "{followed:?}"
    );
    assert!(
        followed
            .iter()
            .all(|command| !command.contains("ws inspect")),
        "{followed:?}"
    );
}

/// #653: a workspace whose only block is a store mismatch gets a `low`
/// disk's release advice first and keeps a `warn` disk's sentence before
/// the move's hint, as a missing store does; with the disk ok again, the
/// move's own advice is back unchanged.
#[tokio::test(flavor = "multi_thread")]
async fn here_puts_a_low_disk_before_a_store_mismatchs_move() {
    let (daemon, repo) = TestDaemon::with_synthetic_repo_and(Preset::Small, |config| {
        config.file.disk.floor =
            reef_daemon::config::DiskAmount::Bytes(reef_daemon::config::ByteSize(1 << 30));
    })
    .await;
    let disk = daemon.handle.state().manager.disk();
    disk.set_free_for_tests(Some(1 << 43));
    let spec = store_spec("mkdir -p \"$REEF_STORE_DIR\"");
    commit_at_root(&repo.root, &[("reef.toml", &spec), ("deps.lock", "v1\n")]).await;
    json(
        &run(
            reef(&daemon),
            &["store", "build", "deps", "--repo", &repo.id],
        )
        .await,
    );
    let ws = json(&run(reef(&daemon), &["ws", "create", "--repo", &repo.id]).await);
    let id = ws["id"].as_str().unwrap();
    let path = PathBuf::from(ws["path"].as_str().unwrap());
    std::fs::write(path.join("deps.lock"), "v2\n").unwrap();
    json(&run(reef(&daemon), &["ws", "snapshot", id]).await);

    let alone = json(&run(reef_at(&daemon, &path), &["-o", "json", "here"]).await);
    assert_eq!(alone["attention"], "store-hash-mismatch", "{alone}");
    let alone_hint = alone["hint"].as_str().unwrap();
    if is_overlay(&alone) {
        assert_eq!(
            alone["next"],
            serde_json::json!(["reef", "describe", "-m"]),
            "{alone}"
        );
        assert!(
            alone_hint
                .starts_with("1 file changed, and the change has no description: describe it."),
            "{alone}"
        );
        let commit = alone["commit_id"].as_str().unwrap();
        assert!(
            alone_hint.contains(&format!(
                "The lockfile no longer matches mounted store deps; `reef ws move {id} --change @` remounts it, and if its new lockfile has no build yet, the move names `reef store build deps --repo {} --rev {commit}`.",
                repo.id
            )),
            "{alone}"
        );
        assert!(
            alone_hint.contains("the move also deletes ignored files"),
            "{alone}"
        );
    } else {
        assert!(
            alone_hint.starts_with("The lockfile no longer matches mounted store deps;"),
            "{alone}"
        );
    }

    disk.set_free_for_tests(Some(1 << 20));
    let low = json(&run(reef_at(&daemon, &path), &["-o", "json", "here"]).await);
    assert_eq!(low["disk_status"]["level"], "low", "{low}");
    assert_eq!(
        low["next"],
        serde_json::json!(["reef", "ws", "list"]),
        "{low}"
    );
    let hint = low["hint"].as_str().unwrap();
    assert!(hint.starts_with("The disk is nearly full"), "{hint}");
    assert!(
        hint.contains(
            "The lockfile no longer matches mounted store deps; `reef here` gives the move that remounts it once space is freed."
        ),
        "{hint}"
    );
    assert!(!hint.contains("--change @"), "{hint}");

    disk.set_free_for_tests(Some(3 << 29));
    let warn = json(&run(reef_at(&daemon, &path), &["-o", "json", "here"]).await);
    assert_eq!(warn["disk_status"]["level"], "warn", "{warn}");
    assert_eq!(warn["next"], alone["next"], "{warn}");
    let hint = warn["hint"].as_str().unwrap();
    assert!(hint.starts_with("Free disk space is getting low"), "{hint}");
    assert!(hint.ends_with(alone_hint), "{hint}");

    disk.set_free_for_tests(Some(1 << 43));
    let ok = json(&run(reef_at(&daemon, &path), &["-o", "json", "here"]).await);
    assert_eq!(ok["hint"], alone["hint"], "{ok}");
    assert_eq!(ok["next"], alone["next"], "{ok}");
}

/// #278: `ws run`'s in-run way out installs with each store's own `build`
/// from `reef.toml`, run from the workspace root as the daemon runs it, so a
/// store mounted below the root or built by something other than npm gets
/// its own command.
#[tokio::test(flavor = "multi_thread")]
async fn ws_run_names_each_stores_own_build() {
    let (daemon, repo) = with_repo().await;
    let spec = "[[store]]\nname = \"web\"\nlockfile = \"web/package-lock.json\"\nmount = \"web/node_modules\"\nbuild = [\"mkdir\", \"-p\", \"web/node_modules/pkg\"]\n\n[[store]]\nname = \"tools\"\nlockfile = \"tools.lock\"\nmount = \"tools\"\nbuild = [\"mkdir\", \"-p\", \"tools/bin\"]\n";
    std::fs::create_dir(repo.root.join("web")).unwrap();
    commit_at_root(
        &repo.root,
        &[
            ("reef.toml", spec),
            ("web/package-lock.json", "{}\n"),
            ("tools.lock", "v1\n"),
        ],
    )
    .await;
    for store in ["web", "tools"] {
        json(
            &run(
                reef(&daemon),
                &["store", "build", store, "--repo", &repo.id],
            )
            .await,
        );
    }

    let output = run(
        reef(&daemon),
        &["ws", "run", "--repo", &repo.id, "--", "true"],
    )
    .await;
    output.clone().assert().success();
    let note = stderr(&output);
    assert!(
        note.contains("reef: web/node_modules is the read-only store web"),
        "{note}"
    );
    if note.contains("fails with EACCES") {
        assert!(
            note.contains(
                "`reef ws run -- sh -c 'rm web/node_modules && mkdir -p web/node_modules/pkg'`"
            ),
            "{note}"
        );
        assert!(
            note.contains("`reef ws run -- sh -c 'rm tools && mkdir -p tools/bin'`"),
            "{note}"
        );
        assert!(!note.contains("&& npm"), "{note}");
    }
}

/// #559: `reef ws run` notes a cargo target directory outside the
/// workspace on stderr, before the command starts, on create and attach.
#[tokio::test(flavor = "multi_thread")]
async fn ws_run_warns_when_cargo_target_dir_is_outside_the_workspace() {
    let (daemon, repo) = with_repo().await;
    let shared = new_dir(&daemon, "shared-cargo-target");
    let anchor = "docs/disk.md#one-target-directory-per-workspace";

    let mut command = reef(&daemon);
    command.env("CARGO_TARGET_DIR", &shared);
    let output = run(command, &["ws", "run", "--repo", &repo.id, "--", "true"]).await;
    output.clone().assert().success();
    let note = stderr(&output);
    assert!(
        note.contains(&format!(
            "reef: Cargo's target directory {}",
            shared.display()
        )),
        "{note}"
    );
    assert!(note.contains(anchor), "{note}");

    let created = create(&daemon, &repo).await;
    let id = created["id"].as_str().unwrap();
    let path = PathBuf::from(created["path"].as_str().unwrap());

    let mut command = reef(&daemon);
    command.env("CARGO_TARGET_DIR", &shared);
    let output = run(
        command,
        &["ws", "run", "--workspace", id, "--keep", "--", "true"],
    )
    .await;
    output.clone().assert().success();
    let note = stderr(&output);
    assert!(note.contains(anchor), "{note}");

    let mut command = reef(&daemon);
    command.env("CARGO_TARGET_DIR", path.join("target"));
    let output = run(
        command,
        &["ws", "run", "--workspace", id, "--keep", "--", "true"],
    )
    .await;
    output.clone().assert().success();
    let note = stderr(&output);
    assert!(!note.contains(anchor), "{note}");

    let env_arg = format!("--env=CARGO_TARGET_DIR={}", shared.display());
    let output = run(
        reef(&daemon),
        &[
            "ws",
            "run",
            "--workspace",
            id,
            "--keep",
            &env_arg,
            "--",
            "true",
        ],
    )
    .await;
    output.clone().assert().success();
    let note = stderr(&output);
    assert!(note.contains(anchor), "{note}");
}

/// `reef` against `daemon`, run from `dir`.
fn reef_at(daemon: &TestDaemon, dir: &Path) -> Command {
    let mut command = reef(daemon);
    command.current_dir(dir);
    command
}

/// A directory under the daemon's temporary directory, created.
fn new_dir(daemon: &TestDaemon, name: &str) -> PathBuf {
    let dir = daemon.tmp.path().join(name);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

/// A plain git repository with one commit on `main`, no jj.
fn plain_git_repo(daemon: &TestDaemon) -> PathBuf {
    let root = new_dir(daemon, "plain-git");
    reef_testing::git::init_repo(&root, &[("README", "plain git\n")]);
    root
}

/// R1.25: `ws run` in a git checkout nobody registered initializes jj
/// alongside git, registers it, says so on stderr, and runs.
#[tokio::test(flavor = "multi_thread")]
async fn ws_run_registers_a_plain_git_repo() {
    let daemon = TestDaemon::start().await;
    let root = plain_git_repo(&daemon);

    let output = run(reef_at(&daemon, &root), &["ws", "run", "--", "true"]).await;
    output.clone().assert().success();
    let text = stderr(&output);
    assert!(
        text.contains(&format!(
            "reef: registered {} and initialized jj alongside git",
            root.display()
        )),
        "{text}"
    );
    assert!(root.join(".jj").is_dir());
    let exclude = std::fs::read_to_string(root.join(".git/info/exclude")).unwrap();
    assert!(exclude.lines().any(|line| line == "/.jj/"), "{exclude}");

    let listed = json(&run(reef(&daemon), &["repo", "list"]).await);
    let listed = listed.as_array().unwrap();
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0]["root"], root.to_str().unwrap());
    assert_eq!(listed[0]["colocated"], true);
}

/// R1.31: a git checkout as `git clone` leaves it, from a remote whose
/// default branch is `develop`: `develop` checked out, `origin/HEAD`
/// pointing at it, and `main` only on the remote. Made with gix, as a clone
/// lays the refs out.
fn cloned_with_default_develop(daemon: &TestDaemon) -> PathBuf {
    use reef_testing::git::{commit, init_repo};
    let root = new_dir(daemon, "clone");
    let main = init_repo(&root, &[("README", "main\n")]);
    let develop = commit(
        &root,
        "refs/remotes/origin/develop",
        Some(&main),
        &[("README", "main\n"), ("DEVELOP", "develop\n")],
    );
    let git = root.join(".git");
    std::fs::rename(
        git.join("refs/heads/main"),
        git.join("refs/remotes/origin/main"),
    )
    .unwrap();
    std::fs::write(git.join("refs/heads/develop"), format!("{develop}\n")).unwrap();
    std::fs::write(git.join("HEAD"), "ref: refs/heads/develop\n").unwrap();
    std::fs::write(
        git.join("refs/remotes/origin/HEAD"),
        "ref: refs/remotes/origin/develop\n",
    )
    .unwrap();
    root
}

/// R1.31 test 2: with no local `main`, a create without a start follows
/// `origin/HEAD` to `develop` and says which bookmark it chose.
#[tokio::test(flavor = "multi_thread")]
async fn default_start_follows_origin_head() {
    let daemon = TestDaemon::start().await;
    let root = cloned_with_default_develop(&daemon);

    let output = run(reef_at(&daemon, &root), &["ws", "create", "-o", "json"]).await;
    let created = json(&output);
    assert_eq!(created["start"], "develop", "{created}");
    let path = Path::new(created["path"].as_str().unwrap());
    assert_eq!(
        std::fs::read_to_string(path.join("DEVELOP")).unwrap(),
        "develop\n"
    );
    assert!(
        !stderr(&output).contains("root checkout"),
        "{}",
        stderr(&output)
    );

    // A named start reports none.
    let output = run(
        reef_at(&daemon, &root),
        &["ws", "create", "--new-on", "develop", "-o", "json"],
    )
    .await;
    assert_eq!(json(&output)["start"], Value::Null);
}

/// R1.31 test 3: with none of the bookmarks, `ws create` and `ws run` start
/// on the root checkout's change, report it, and say so on stderr.
#[tokio::test(flavor = "multi_thread")]
async fn default_start_falls_back_and_says_so() {
    let daemon = TestDaemon::start().await;
    let root = new_dir(&daemon, "feature-only");
    reef_testing::git::init_repo(&root, &[("README", "feature\n")]);
    let git = root.join(".git");
    std::fs::rename(git.join("refs/heads/main"), git.join("refs/heads/feature")).unwrap();
    std::fs::write(git.join("HEAD"), "ref: refs/heads/feature\n").unwrap();
    let line = "reef: no main, master or trunk bookmark; starting on the root checkout's change (pass --new-on <branch>)";

    let output = run(reef_at(&daemon, &root), &["ws", "create", "-o", "json"]).await;
    let created = json(&output);
    assert_eq!(created["start"], "root checkout", "{created}");
    assert!(stderr(&output).contains(line), "{}", stderr(&output));
    let path = Path::new(created["path"].as_str().unwrap());
    assert_eq!(
        std::fs::read_to_string(path.join("README")).unwrap(),
        "feature\n"
    );

    let output = run(
        reef_at(&daemon, &root),
        &["ws", "run", "-o", "json", "--", "true"],
    )
    .await;
    let report = json(&output);
    assert_eq!(report["start"], "root checkout", "{report}");
    assert!(stderr(&output).contains(line), "{}", stderr(&output));

    // `--new-on` names the start: no line.
    let output = run(
        reef_at(&daemon, &root),
        &["ws", "create", "--new-on", "feature", "-o", "json"],
    )
    .await;
    assert_eq!(json(&output)["start"], Value::Null);
    assert!(!stderr(&output).contains(line), "{}", stderr(&output));
}

/// R1.25: an existing jj repository is registered without initializing
/// anything, and only the first command says so.
#[tokio::test(flavor = "multi_thread")]
async fn ws_create_registers_an_existing_jj_repo() {
    let daemon = TestDaemon::start().await;
    let root = new_dir(&daemon, "jj-repo");
    let at = root.clone();
    tokio::task::spawn_blocking(move || init_synthetic_repo(&at, Preset::Small))
        .await
        .unwrap();

    let output = run(reef_at(&daemon, &root), &["ws", "create", "-o", "json"]).await;
    let created = json(&output);
    assert!(created["path"].is_string(), "{created}");
    let text = stderr(&output);
    assert!(
        text.contains(&format!("reef: registered {}\n", root.display())),
        "{text}"
    );
    assert!(!text.contains("initialized"), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn implicit_registration_is_once() {
    let daemon = TestDaemon::start().await;
    let root = plain_git_repo(&daemon);
    let first = run(reef_at(&daemon, &root), &["ws", "create"]).await;
    json(&first);
    assert!(stderr(&first).contains("registered"), "{}", stderr(&first));

    let second = run(reef_at(&daemon, &root), &["ws", "create"]).await;
    json(&second);
    assert!(
        !stderr(&second).contains("registered"),
        "{}",
        stderr(&second)
    );
    let listed = json(&run(reef(&daemon), &["repo", "list"]).await);
    assert_eq!(listed.as_array().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn no_register_flag_keeps_not_found() {
    let daemon = TestDaemon::start().await;
    let root = plain_git_repo(&daemon);

    let output = run(
        reef_at(&daemon, &root),
        &["--no-register", "-o", "json", "ws", "run", "--", "true"],
    )
    .await;
    let text = failed(&output, 3, "not_found");
    assert!(text.contains("repository containing"), "{text}");
    assert!(!root.join(".jj").exists());

    std::fs::write(
        daemon.state_dir().join("config.toml"),
        "[repo]\nauto_register = false\n",
    )
    .unwrap();
    let output = run(reef_at(&daemon, &root), &["ws", "create"]).await;
    let text = failed(&output, 3, "not_found");
    assert!(text.contains("repository containing"), "{text}");
    assert!(!root.join(".jj").exists());
    let listed = json(&run(reef(&daemon), &["repo", "list"]).await);
    assert_eq!(listed.as_array().unwrap().len(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn git_worktree_is_refused() {
    let daemon = TestDaemon::start().await;
    let worktree = new_dir(&daemon, "worktree");
    std::fs::write(
        worktree.join(".git"),
        "gitdir: /elsewhere/.git/worktrees/w\n",
    )
    .unwrap();

    let output = run(reef_at(&daemon, &worktree), &["ws", "create"]).await;
    let text = failed(&output, 2, "invalid_argument");
    assert!(text.contains("worktree or submodule"), "{text}");
    assert!(!worktree.join(".jj").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn empty_dir_is_not_found() {
    let daemon = TestDaemon::start().await;
    let empty = new_dir(&daemon, "empty");

    let output = run(
        reef_at(&daemon, &empty),
        &["-o", "json", "ws", "run", "--", "true"],
    )
    .await;
    let text = failed(&output, 3, "not_found");
    assert!(text.contains("run git init first"), "{text}");
    assert!(!empty.join(".jj").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn repo_register_no_init() {
    let daemon = TestDaemon::start().await;
    let root = plain_git_repo(&daemon);
    let path = root.to_str().unwrap();

    let output = run(reef(&daemon), &["repo", "register", "--no-init", path]).await;
    failed(&output, 3, "not_found");
    assert!(!root.join(".jj").exists());

    let output = run(reef(&daemon), &["repo", "register", path]).await;
    let registered = json(&output);
    assert_eq!(registered["root"], path);
    assert_eq!(registered["colocated"], true);
    assert!(
        stderr(&output).contains("initialized jj alongside git"),
        "{}",
        stderr(&output)
    );
}

// R1.26: the agent-facing contract (ADR 0025).

/// Every runnable command as its words, from the guide's JSON form.
fn leaf_commands(state: &Path) -> Vec<Vec<String>> {
    let value = json(&reef_in(state).args(["-o", "json"]).output().unwrap());
    assert!(value["guide"].as_str().unwrap().starts_with("# Reef"));
    serde_json::from_value(value["commands"].clone()).unwrap()
}

/// The subcommands `--help-all` lists for `path`, without clap's `help`.
fn help_commands(state: &Path, path: &[String]) -> Vec<String> {
    let output = reef_in(state)
        .args(path)
        .arg("--help-all")
        .output()
        .unwrap();
    output.clone().assert().success();
    stdout(&output)
        .lines()
        .skip_while(|line| *line != "Commands:")
        .skip(1)
        .take_while(|line| !line.is_empty())
        .filter_map(|line| line.split_whitespace().next())
        .filter(|name| *name != "help")
        .map(str::to_owned)
        .collect()
}

/// Whether the command at `path` runs without a subcommand though it has
/// some: its help's usage has a line naming no `<COMMAND>`.
fn runs_alone(state: &Path, path: &[String]) -> bool {
    if path.is_empty() {
        return false;
    }
    let output = reef_in(state).args(path).arg("--help").output().unwrap();
    let text = stdout(&output);
    let mut usage = text
        .lines()
        .skip_while(|line| !line.starts_with("Usage:"))
        .take_while(|line| !line.is_empty());
    usage.any(|line| !line.contains("<COMMAND>"))
}

/// Whether `next` is `reef`, then global flags with their values, then a
/// command's words and its arguments.
fn is_real_command(next: &[String], commands: &[Vec<String>]) -> bool {
    let Some((first, mut rest)) = next.split_first() else {
        return false;
    };
    if first != "reef" {
        return false;
    }
    while let [flag, _value, tail @ ..] = rest {
        if !flag.starts_with("--") {
            break;
        }
        rest = tail;
    }
    commands
        .iter()
        .any(|command| rest.len() >= command.len() && rest[..command.len()] == command[..])
}

/// `error.next` of a failed command's JSON.
fn next_of(output: &Output) -> Vec<String> {
    let value: Value = serde_json::from_str(&stdout(output)).unwrap();
    serde_json::from_value(value["error"]["next"].clone())
        .unwrap_or_else(|e| panic!("{e}: {value}"))
}

fn words(argv: &[String]) -> Vec<&str> {
    argv.iter().map(String::as_str).collect()
}

#[test]
fn no_args_prints_guide_and_exits_zero() {
    let tmp = short_tempdir();
    let state = tmp.path().join("state");
    let output = reef_in(&state).output().unwrap();
    output.clone().assert().success();
    let text = stdout(&output);
    assert!(text.starts_with("# Reef\n"), "{text}");
    // The long form's budget (`cli/guide.rs`), 2,060 since R3.26's
    // dependents line.
    assert!(text.len() <= 2060, "{} bytes", text.len());
    assert!(!text.contains("reef:long"), "{text}");
    assert!(text.contains("reef ws run -- <command>"), "{text}");
    for args in [&["guide"][..], &["agent-guide"], &["gui"]] {
        let output = reef_in(&state).args(args).output().unwrap();
        assert_eq!(stdout(&output), text, "{args:?}");
    }
    let short = stdout(&reef_in(&state).args(["guide", "--short"]).output().unwrap());
    assert!(
        text.starts_with(&short) && short.len() < text.len(),
        "{short}"
    );
    assert!(short.lines().count() <= 40);
    assert!(!state.exists(), "no daemon was started");
}

#[test]
fn guide_json_lists_every_leaf_command() {
    let tmp = short_tempdir();
    let state = tmp.path().join("state");
    let mut listed = leaf_commands(&state);
    // The same tree, walked through `--help`.
    let mut walked = Vec::new();
    let mut pending = vec![Vec::<String>::new()];
    while let Some(path) = pending.pop() {
        let children = help_commands(&state, &path);
        for child in &children {
            let mut child_path = path.clone();
            child_path.push(child.clone());
            pending.push(child_path);
        }
        // A command that runs by itself beside its subcommands prints a
        // usage line without `<COMMAND>`.
        if children.is_empty() || runs_alone(&state, &path) {
            walked.push(path);
        }
    }
    listed.sort();
    walked.sort();
    assert_eq!(listed, walked);
    assert!(listed.contains(&vec!["ws".to_owned(), "run".to_owned()]));
    assert!(listed.contains(&vec!["here".to_owned()]));
}

#[test]
fn help_fits_sixty_lines() {
    let tmp = short_tempdir();
    let state = tmp.path().join("state");
    let mut paths = vec![Vec::new()];
    paths.extend(
        help_commands(&state, &[])
            .into_iter()
            .map(|noun| vec![noun]),
    );
    for command in leaf_commands(&state) {
        paths.push(command);
    }
    for path in paths {
        let output = reef_in(&state).args(&path).arg("--help").output().unwrap();
        let lines = stdout(&output).lines().count();
        assert!(lines <= 60, "reef {} --help: {lines} lines", path.join(" "));
    }
}

/// The root's help is the golden file, at most 512 bytes, `ws list` first
/// (#122): every live agent in R2.17's benchmark read it first.
#[test]
fn root_help_fits_its_budget() {
    let tmp = short_tempdir();
    let state = tmp.path().join("state");
    let golden = include_str!("../src/cli/help.txt");
    assert!(golden.len() <= 512, "{} bytes", golden.len());
    assert!(golden.lines().count() <= 15);
    let first = golden.lines().find(|line| line.starts_with("  ")).unwrap();
    assert!(first.trim_start().starts_with("ws list "), "{first}");
    for args in [
        &["--help"][..],
        &["-h"],
        &["help"],
        &["-o", "json", "--help"],
    ] {
        let output = reef_in(&state).args(args).output().unwrap();
        output.clone().assert().success();
        assert_eq!(stdout(&output), golden, "{args:?}");
    }
    assert!(!state.exists(), "no daemon was started");
}

/// The root's help names every command, so a new one fails here until it
/// is listed, and no agent harness.
#[test]
fn root_help_names_every_command() {
    let tmp = short_tempdir();
    let state = tmp.path().join("state");
    let text = stdout(&reef_in(&state).arg("--help").output().unwrap());
    let words: Vec<&str> = text
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
        .collect();
    for command in help_commands(&state, &[]) {
        // R3.03: `completions` left the first screen for `identity`, and
        // R3.04 `restore` for `provenance`; both are in `--help-all`, and
        // `reef backup --help` names `restore`. R3.05's `job` never joined
        // it: agents do not schedule checks, the landing service will. Nor
        // R3.06's `executor`: an operator runs it, not an agent. R3.07's
        // `policy` is in `--help-all` and the agent guide's long part: the
        // first screen is at its budget. So are R3.09's `propose` and
        // `proposal`, until the landing service makes proposing how work
        // lands (R3.13). R3.25's `conflict` is in `--help-all`, and `reef
        // status` and the conflicted refusals name it where an agent meets
        // a conflict. R3.12's `comment` is in `--help-all`; the MCP server's
        // instructions and the harness hooks deliver instructions. #258's
        // `publish` took the place of `store` and `backup`, which an
        // operator runs; both are in `--help-all`. #259's `rebase` took the
        // place of `ui`, which a person runs; `fetch` is in `--help-all`
        // (`rebase` fetches). R3.32's `ask` is in `--help-all` and the agent
        // guide, where an agent that is stuck reads it. R3.47's `revert` is
        // in `--help-all`: a person reverts landed work, and an agent
        // reverts in its workspace with jj.
        if command == "completions"
            || command == "ui"
            || command == "fetch"
            || command == "store"
            || command == "backup"
            || command == "restore"
            || command == "job"
            || command == "executor"
            || command == "policy"
            || command == "propose"
            || command == "proposal"
            || command == "land"
            || command == "landing"
            || command == "conflict"
            || command == "comment"
            || command == "ask"
            || command == "inbox"
            || command == "revert"
        {
            continue;
        }
        assert!(words.contains(&command.as_str()), "{command}: {text}");
    }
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
    ] {
        assert!(!lower.contains(harness), "{harness}: {text}");
    }
}

/// No command's help names an agent harness (#118), except `--agents`'s
/// list of the harnesses `reef init` writes for.
#[test]
fn no_help_names_a_harness() {
    let tmp = short_tempdir();
    let state = tmp.path().join("state");
    let mut paths: Vec<Vec<String>> = help_commands(&state, &[])
        .into_iter()
        .map(|noun| vec![noun])
        .collect();
    paths.extend(leaf_commands(&state));
    for path in paths {
        let text = stdout(&reef_in(&state).args(&path).arg("--help").output().unwrap());
        let name = path.join(" ");
        for line in text
            .lines()
            .filter(|line| !line.contains("possible values"))
        {
            let lower = line.to_lowercase();
            for harness in [
                "claude",
                "codex",
                "cursor",
                "opencode",
                "gemini",
                "anthropic",
                "openai",
                "gpt",
            ] {
                assert!(!lower.contains(harness), "reef {name} --help: {line}");
            }
        }
    }
}

/// `--help-all` is clap's full help, global options included, at the
/// root and on every command.
#[test]
fn help_all_is_the_full_help() {
    let tmp = short_tempdir();
    let state = tmp.path().join("state");
    let output = reef_in(&state).arg("--help-all").output().unwrap();
    output.clone().assert().success();
    let text = stdout(&output);
    for line in [
        "version control built for a world where AI agents write most of the code",
        "Create, list, inspect, and release workspaces",
        "Print a shell completion script",
    ]
    .into_iter()
    .chain(GLOBAL_OPTIONS)
    {
        assert!(text.contains(line), "{line}: {text}");
    }
    let text = stdout(
        &reef_in(&state)
            .args(["ws", "list", "--help-all"])
            .output()
            .unwrap(),
    );
    assert!(text.contains("--state-dir <DIR>"), "{text}");
    assert!(text.contains("--repo <REPO>"), "{text}");
}

/// Every command's `--help` stays within a byte budget, and shows no
/// global option but `-o`: they live in `--help-all` (#122, ADR 0051).
#[test]
fn short_help_fits_its_budget() {
    let tmp = short_tempdir();
    let state = tmp.path().join("state");
    let mut paths: Vec<Vec<String>> = help_commands(&state, &[])
        .into_iter()
        .map(|noun| vec![noun])
        .collect();
    paths.extend(leaf_commands(&state));
    for path in paths {
        let output = reef_in(&state).args(&path).arg("--help").output().unwrap();
        let text = stdout(&output);
        let name = path.join(" ");
        assert!(
            text.len() <= SHORT_HELP_BYTES,
            "reef {name} --help: {} bytes",
            text.len()
        );
        for global in [
            "--state-dir <DIR>",
            "--socket <PATH>",
            "--no-autostart",
            "--timeout <DURATION>",
            "--agent <NAME>",
        ] {
            assert!(!text.contains(global), "reef {name} --help: {global}");
        }
        assert!(text.contains("--help-all"), "reef {name} --help");
    }
}

/// The byte budget of a command's `--help`: the largest at #122, rounded
/// up to 128 (ADR 0051).
const SHORT_HELP_BYTES: usize = 2_176;

/// A noun without its verb prints its short help, as a usage error.
#[test]
fn missing_subcommand_is_short() {
    let tmp = short_tempdir();
    let state = tmp.path().join("state");
    for noun in ["ws", "presence", "op"] {
        let output = reef_in(&state).arg(noun).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{noun}");
        let text = format!(
            "{}{}",
            stdout(&output),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            text.len() <= SHORT_HELP_BYTES,
            "reef {noun}: {} bytes",
            text.len()
        );
        assert!(!text.contains("--state-dir"), "reef {noun}: {text}");
    }
}

/// The options `--help` hides and `--help-all` shows.
const GLOBAL_OPTIONS: [&str; 10] = [
    "--state-dir",
    "--socket",
    "--config",
    "--no-autostart",
    "--no-register",
    "--timeout",
    "--quiet",
    "--verbose",
    "--agent",
    "--remote",
];

/// Completions still offer every global option, though `--help` hides them.
#[test]
fn completions_list_every_global_option() {
    let tmp = short_tempdir();
    let state = tmp.path().join("state");
    let output = reef_in(&state)
        .args(["completions", "bash"])
        .output()
        .unwrap();
    output.clone().assert().success();
    let text = stdout(&output);
    for flag in GLOBAL_OPTIONS.into_iter().chain(["--help-all"]) {
        assert!(text.contains(flag), "{flag}");
    }
    for command in help_commands(&state, &[]) {
        assert!(text.contains(&command), "{command}");
    }
}

/// Every command finishes with stdin closed: none prompts, pages, or
/// waits on input. Run against a live daemon from a registered checkout,
/// so each command gets past connecting; `ws run -- cat` is the one whose
/// child reads stdin. `daemon run`, `start`, and `stop` are left out: they
/// start a daemon or signal this process, which hosts the test daemon.
#[tokio::test(flavor = "multi_thread")]
async fn every_command_completes_with_stdin_closed() {
    let (daemon, repo) = with_repo().await;
    let state = daemon.state_dir().to_owned();
    let mut lines: Vec<Vec<String>> = Vec::new();
    for mut command in leaf_commands(&state) {
        // `op watch`, `presence watch` and `inbox watch` wait 30 s by default.
        if command == ["op", "watch"]
            || command == ["presence", "watch"]
            || command == ["inbox", "watch"]
        {
            command.extend(["--for".to_owned(), "1".to_owned()]);
        }
        // `executor run` serves until stopped.
        if command == ["executor", "run"] {
            command.extend(["--once", "--wait", "1s"].map(str::to_owned));
        }
        // `ui` never opens a browser here (stdout is not a terminal), and
        // `--print` asks for no launch file either.
        if command == ["ui"] {
            command.push("--print".to_owned());
        }
        if command.first().is_some_and(|noun| noun == "daemon")
            && command.get(1).is_some_and(|verb| verb != "status")
        {
            continue;
        }
        // `ws run bogus` would make a workspace to fail in; `ws run -- cat`
        // below covers the command that runs.
        if command != ["ws", "run"] {
            let mut bogus = command.clone();
            bogus.push("bogus".to_owned());
            lines.push(bogus);
        }
        lines.push(command);
    }
    for line in [
        &["ws", "run", "--", "cat"][..],
        &["repo", "register", "."],
        &[],
    ] {
        lines.push(line.iter().map(|word| (*word).to_owned()).collect());
    }
    let root = repo.root.clone();
    tokio::task::spawn_blocking(move || {
        for line in lines {
            let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_reef"));
            for var in [
                "REEF_SOCKET",
                "REEF_CONFIG",
                "REEF_OUTPUT",
                "REEF_WORKSPACE",
                "REEF_AGENT",
                "REEF_MODEL",
                "REEF_TASK",
                "AI_AGENT",
                "CLAUDECODE",
                "CLAUDE_CODE_SESSION_ID",
            ] {
                command.env_remove(var);
            }
            command
                .env("REEF_STATE_DIR", &state)
                .current_dir(&root)
                .arg("--no-autostart")
                .args(&line)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let mut child = command.spawn().unwrap();
            let started = Instant::now();
            // Generous: a real `ws gc` or `ws create` under a loaded test
            // run takes seconds. A command waiting on stdin never finishes.
            while child.try_wait().unwrap().is_none() {
                if started.elapsed() > Duration::from_secs(60) {
                    let _ = child.kill();
                    panic!("reef {} did not finish with stdin closed", line.join(" "));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            eprintln!("TIMING {:?} {}", started.elapsed(), line.join(" "));
        }
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_store_error_carries_next() {
    let (daemon, repo) = with_repo().await;
    let spec = store_spec("mkdir -p \"$REEF_STORE_DIR\"");
    commit_at_root(&repo.root, &[("reef.toml", &spec), ("deps.lock", "v1\n")]).await;

    let output = run(
        reef(&daemon),
        &[
            "ws",
            "create",
            "-o",
            "json",
            "--require-stores",
            "--repo",
            &repo.id,
        ],
    )
    .await;
    failed(&output, 6, "unavailable");
    let value: Value = serde_json::from_str(&stdout(&output)).unwrap();
    let message = value["error"]["message"].as_str().unwrap();
    assert!(
        !message.contains("reef "),
        "the fix is not in the message: {message}"
    );
    assert!(value["error"]["hint"].is_string(), "{value}");
    let next = next_of(&output);
    assert_eq!(next[..4], ["reef", "store", "build", "deps"]);
    assert_eq!(next[4..6], ["--repo", repo.id.as_str()]);
    assert_eq!(next[6], "--rev");
    assert_eq!(next.len(), 8, "{next:?}");
    assert!(is_real_command(&next, &leaf_commands(daemon.state_dir())));

    let output = run(
        reef(&daemon),
        &[
            "-o",
            "text",
            "ws",
            "create",
            "--require-stores",
            "--repo",
            &repo.id,
        ],
    )
    .await;
    output.clone().assert().code(6);
    let text = stderr(&output);
    assert!(
        text.contains(&format!("\nnext: {}\n", next.join(" "))),
        "{text}"
    );
    let ws = json(&run(reef(&daemon), &["ws", "create", "--repo", &repo.id]).await);
    assert_eq!(ws["attention"], "store-missing");
    assert_eq!(ws["next"], serde_json::json!(next));

    // Run verbatim, it fixes what it was given for.
    json(&run(reef(&daemon), &words(&next[1..])).await);
    json(&run(reef(&daemon), &["ws", "create", "--repo", &repo.id]).await);
}

/// #188 test 6: a create that reaches its deadline says the base build
/// goes on and that running the command again waits for it; nothing is
/// left behind, and a retry succeeds.
#[tokio::test(flavor = "multi_thread")]
async fn create_timeout_explains_the_base_cache() {
    let (daemon, repo) = with_repo().await;
    let check = |error: &Value| {
        let message = error["message"].as_str().unwrap();
        assert!(
            message.contains("create the workspace within 1ms"),
            "{error}"
        );
        let hint = error["hint"].as_str().unwrap();
        assert!(hint.contains("base cache"), "{error}");
        assert!(hint.contains("--timeout"), "{error}");
        assert!(error.get("next").is_none(), "{error}");
    };

    // `ws create`.
    let output = run(
        reef(&daemon),
        &["--timeout", "1ms", "ws", "create", "--repo", &repo.id],
    )
    .await;
    let text = failed(&output, 6, "unavailable");
    check(&json_error(&output));
    assert!(
        text.lines()
            .any(|line| line.starts_with("hint: ") && line.contains("base cache")),
        "{text}"
    );

    // `ws run` fails before its command starts.
    let output = run(
        reef(&daemon),
        &[
            "--timeout",
            "1ms",
            "-o",
            "json",
            "ws",
            "run",
            "--repo",
            &repo.id,
            "--",
            "sh",
            "-c",
            "echo ran-188",
        ],
    )
    .await;
    failed(&output, 6, "unavailable");
    check(&json_error(&output));
    assert!(!stdout(&output).contains("ran-188"), "{}", stdout(&output));
    assert!(!stderr(&output).contains("ran-188"), "{}", stderr(&output));

    // A retry works, and no create got as far as a row.
    let created = create(&daemon, &repo).await;
    let all = json(&run(reef(&daemon), &["-o", "json", "ws", "list", "--all"]).await);
    let all = all.as_array().unwrap();
    assert_eq!(all.len(), 1, "{all:?}");
    assert_eq!(all[0]["id"], created["id"]);
}

/// Stdout's JSON error object, `{"error": ...}`'s inside.
fn json_error(output: &Output) -> Value {
    let value: Value = serde_json::from_str(&stdout(output)).unwrap();
    value["error"].clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn every_next_is_a_real_command() {
    let (daemon, repo) = with_repo().await;
    let commands = leaf_commands(daemon.state_dir());
    let mut nexts = Vec::new();

    // A released workspace: create another, which works as given.
    let created = create(&daemon, &repo).await;
    let id = created["id"].as_str().unwrap();
    json(&run(reef(&daemon), &["ws", "release", id]).await);
    let output = run(reef(&daemon), &["ws", "release", id]).await;
    failed(&output, 5, "conflict");
    let next = next_of(&output);
    assert_eq!(next, ["reef", "ws", "create", "--repo", repo.id.as_str()]);
    json(&run(reef(&daemon), &words(&next[1..])).await);
    nexts.push(next);

    // A workspace nobody has: list them.
    let output = run(reef(&daemon), &["ws", "inspect", "abcdabcdabcdabcd"]).await;
    failed(&output, 3, "not_found");
    let next = next_of(&output);
    assert_eq!(next, ["reef", "ws", "list", "--all"]);
    nexts.push(next);

    // A checkout no registered repository contains: register it, which
    // works as given.
    let plain = plain_git_repo(&daemon);
    let output = run(reef_at(&daemon, &plain), &["--no-register", "ws", "create"]).await;
    failed(&output, 3, "not_found");
    let next = next_of(&output);
    assert_eq!(next, ["reef", "repo", "register", plain.to_str().unwrap()]);
    json(&run(reef(&daemon), &words(&next[1..])).await);
    nexts.push(next);

    // A path that does not exist: a hint, and the registered repositories.
    let output = run(
        reef(&daemon),
        &["ws", "create", "--repo", "/nonexistent/repo"],
    )
    .await;
    let text = failed(&output, 3, "not_found");
    assert!(
        text.contains("\nhint: /nonexistent/repo does not exist"),
        "{text}"
    );
    let next = next_of(&output);
    assert_eq!(next, ["reef", "repo", "list"]);
    nexts.push(next);

    // No daemon on the socket: start it.
    let output = run(
        reef(&daemon),
        &["--socket", "/nonexistent/reef.sock", "ws", "list"],
    )
    .await;
    failed(&output, 6, "unavailable");
    nexts.push(next_of(&output));

    for next in &nexts {
        assert!(is_real_command(next, &commands), "{next:?} in {commands:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn here_inside_ws_run() {
    let (daemon, repo) = with_repo().await;
    let created = create(&daemon, &repo).await;
    let id = created["id"].as_str().unwrap();
    let here = env!("CARGO_BIN_EXE_reef");

    let output = run(
        reef(&daemon),
        &[
            "ws",
            "run",
            "--workspace",
            id,
            "--keep",
            "--",
            here,
            "here",
            "-o",
            "json",
        ],
    )
    .await;
    let value = json(&output);
    assert_eq!(value["in_workspace"], true, "{value}");
    assert_eq!(value["id"], id, "{value}");
    assert_eq!(value["path"], created["path"], "{value}");
    assert_eq!(value["lease"]["state"], "active", "{value}");
    // `ws run` releases it, so there is nothing for the agent to run.
    assert_eq!(value["next"], serde_json::json!([]), "{value}");
    assert!(
        value["hint"].as_str().unwrap().contains("ws run"),
        "{value}"
    );

    let output = run(
        reef(&daemon),
        &[
            "ws",
            "run",
            "--workspace",
            id,
            "--keep",
            "--",
            here,
            "here",
            "-o",
            "text",
        ],
    )
    .await;
    output.clone().assert().success();
    let text = stdout(&output);
    assert!(text.lines().count() <= 12, "{text}");
    assert!(
        text.starts_with(&format!("workspace:     {id}\n")),
        "{text}"
    );
    assert!(text.contains("\nlease:         active, "), "{text}");
}

/// #559: `reef here` names a cargo target directory outside the workspace.
#[tokio::test(flavor = "multi_thread")]
async fn here_warns_when_cargo_target_dir_is_outside_the_workspace() {
    let (daemon, repo) = with_repo().await;
    let created = create(&daemon, &repo).await;
    let path = PathBuf::from(created["path"].as_str().unwrap());
    let baseline = json(&run(reef_at(&daemon, &path), &["here", "-o", "json"]).await);
    let plain_hint = baseline["hint"].as_str().unwrap();
    assert!(
        !plain_hint.contains("docs/disk.md#one-target-directory-per-workspace"),
        "{baseline}"
    );

    let shared = new_dir(&daemon, "shared-cargo-target");
    let mut command = reef_at(&daemon, &path);
    command.env("CARGO_TARGET_DIR", &shared);
    let value = json(&run(command, &["here", "-o", "json"]).await);
    let hint = value["hint"].as_str().unwrap();
    assert!(
        hint.contains("docs/disk.md#one-target-directory-per-workspace"),
        "{value}"
    );
    assert!(
        hint.contains(shared.to_str().unwrap()),
        "the hint names the target directory: {value}"
    );
    assert_eq!(value["next"], baseline["next"], "{value}");
}

/// #559: a cargo target directory inside the workspace gets no warning.
#[tokio::test(flavor = "multi_thread")]
async fn here_accepts_a_cargo_target_dir_inside_the_workspace() {
    let (daemon, repo) = with_repo().await;
    let created = create(&daemon, &repo).await;
    let path = PathBuf::from(created["path"].as_str().unwrap());
    let baseline = json(&run(reef_at(&daemon, &path), &["here", "-o", "json"]).await);

    let mut command = reef_at(&daemon, &path);
    command.env("CARGO_TARGET_DIR", path.join("target"));
    let value = json(&run(command, &["here", "-o", "json"]).await);
    assert_eq!(value["hint"], baseline["hint"], "{value}");
    assert_eq!(value["next"], baseline["next"], "{value}");
}

/// #559: `reef here` warns for a shared cargo build directory.
#[tokio::test(flavor = "multi_thread")]
async fn here_warns_when_cargo_build_dir_is_outside_the_workspace() {
    let (daemon, repo) = with_repo().await;
    let created = create(&daemon, &repo).await;
    let path = PathBuf::from(created["path"].as_str().unwrap());
    let baseline = json(&run(reef_at(&daemon, &path), &["here", "-o", "json"]).await);

    let shared = new_dir(&daemon, "shared-cargo-build");
    let mut command = reef_at(&daemon, &path);
    command.env("CARGO_BUILD_BUILD_DIR", &shared);
    let value = json(&run(command, &["here", "-o", "json"]).await);
    let hint = value["hint"].as_str().unwrap();
    assert!(hint.contains("build directory"), "{value}");
    assert!(hint.contains("CARGO_BUILD_BUILD_DIR"), "{value}");
    assert!(hint.contains(shared.to_str().unwrap()), "{value}");
    assert!(
        hint.contains("docs/disk.md#one-target-directory-per-workspace"),
        "{value}"
    );
    assert_eq!(value["next"], baseline["next"], "{value}");
}

/// #559: `reef here` reads `.cargo/config.toml` from the directory it runs
/// in when that directory is inside the workspace.
#[tokio::test(flavor = "multi_thread")]
async fn here_searches_cargo_config_from_the_current_directory() {
    let (daemon, repo) = with_repo().await;
    let created = create(&daemon, &repo).await;
    let path = PathBuf::from(created["path"].as_str().unwrap());
    let shared = new_dir(&daemon, "config-shared-cargo-target");
    let sub = path.join("sub");
    std::fs::create_dir_all(sub.join(".cargo")).unwrap();
    std::fs::write(
        sub.join(".cargo/config.toml"),
        format!("[build]\ntarget-dir = \"{}\"\n", shared.display()),
    )
    .unwrap();

    let root = json(&run(reef_at(&daemon, &path), &["here", "-o", "json"]).await);
    assert!(
        !root["hint"]
            .as_str()
            .unwrap()
            .contains("docs/disk.md#one-target-directory-per-workspace"),
        "{root}"
    );
    let value = json(&run(reef_at(&daemon, &sub), &["here", "-o", "json"]).await);
    let hint = value["hint"].as_str().unwrap();
    assert!(hint.contains(shared.to_str().unwrap()), "{value}");
    assert!(
        hint.contains("docs/disk.md#one-target-directory-per-workspace"),
        "{value}"
    );
    assert_eq!(value["next"], root["next"], "{value}");
}

#[tokio::test(flavor = "multi_thread")]
async fn here_by_path() {
    let (daemon, repo) = with_repo().await;
    let created = create(&daemon, &repo).await;
    let id = created["id"].as_str().unwrap();
    let path = PathBuf::from(created["path"].as_str().unwrap());
    let inside = first_entry(&path, true);

    let value = json(&run(reef_at(&daemon, &inside), &["-o", "json", "here"]).await);
    assert_eq!(value["in_workspace"], true, "{value}");
    assert_eq!(value["id"], id, "{value}");
    // Nothing written: the sync records no snapshot, and no disk walk.
    assert_eq!(
        value["last_snapshot_op"], created["last_snapshot_op"],
        "{value}"
    );
    assert!(value.get("disk_usage").is_none(), "{value}");
    assert_eq!(
        value["next"],
        serde_json::json!(["reef", "ws", "release", id])
    );

    assert_eq!(value["step"], "work", "{value}");

    std::fs::write(inside.join("new-file"), "edit\n").unwrap();
    let value = json(
        &run(
            reef_at(&daemon, &inside),
            &["-o", "json", "here", "--snapshot"],
        )
        .await,
    );
    assert!(value["last_snapshot_op"].is_string(), "{value}");
    // #262: the change's next step follows the files on disk.
    assert_eq!(value["step"], "describe", "{value}");
    assert_eq!(value["changed_file_count"], 1, "{value}");
    assert_eq!(value["next"], serde_json::json!(["reef", "describe", "-m"]));

    let output = run(reef_at(&daemon, &path), &["-o", "text", "here"]).await;
    output.clone().assert().success();
    let text = stdout(&output);
    assert!(text.lines().count() <= 12, "{text}");
    assert!(text.contains(", 1 file changed, step describe"), "{text}");
    assert!(
        text.ends_with("next:          reef describe -m\n"),
        "{text}"
    );

    // Described in a repository with no policy and no proposal: publish
    // is named, and `next` is the release.
    std::fs::write(inside.join("second-file"), "edit\n").unwrap();
    json(
        &run(
            reef_at(&daemon, &inside),
            &["describe", "-m", "Add two files"],
        )
        .await,
    );
    let value = json(&run(reef_at(&daemon, &inside), &["here"]).await);
    assert_eq!(value["step"], "publish", "{value}");
    assert_eq!(value["changed_file_count"], 2, "{value}");
    assert!(
        value["hint"].as_str().unwrap().contains("reef publish"),
        "{value}"
    );
    assert_eq!(
        value["next"],
        serde_json::json!(["reef", "ws", "release", id])
    );
    let brief = run(reef_at(&daemon, &inside), &["-o", "brief", "here"]).await;
    let brief = json(&brief);
    assert_eq!(brief["step"], "publish", "{brief}");
    assert!(brief.get("lease").is_none(), "{brief}");

    // Released: the directory is gone, and REEF_WORKSPACE still answers.
    json(&run(reef(&daemon), &["ws", "release", id]).await);
    let mut command = reef(&daemon);
    command.env("REEF_WORKSPACE", id);
    let value = json(&run(command, &["here"]).await);
    assert_eq!(value["state"], "released", "{value}");
    assert_eq!(
        value["next"],
        serde_json::json!(["reef", "ws", "create", "--repo", repo.id])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn here_outside() {
    let (daemon, repo) = with_repo().await;
    let output = run(reef_at(&daemon, &repo.root), &["here"]).await;
    let value = json(&output);
    assert_eq!(value["in_workspace"], false, "{value}");
    assert_eq!(value["repo"]["id"], repo.id.as_str(), "{value}");
    assert_eq!(
        value["next"],
        serde_json::json!(["reef", "ws", "run", "--"])
    );

    let elsewhere = new_dir(&daemon, "elsewhere");
    let output = run(reef_at(&daemon, &elsewhere), &["-o", "text", "here"]).await;
    output.clone().assert().success();
    let text = stdout(&output);
    assert!(
        text.contains("\nrepo:      none registered here\n"),
        "{text}"
    );
    assert!(
        text.ends_with("next:      reef ws run -- <command>\n"),
        "{text}"
    );
    assert_eq!(stderr(&output), "");
}

#[tokio::test(flavor = "multi_thread")]
async fn aliases_and_prefixes_resolve() {
    let (daemon, repo) = with_repo().await;
    let created = create(&daemon, &repo).await;
    let id = created["id"].as_str().unwrap();
    for args in [
        &["workspace", "ls"][..],
        &["ws", "ls"],
        &["w", "l"],
        &["ws", "li"],
    ] {
        let listed = json(&run(reef(&daemon), args).await);
        assert_eq!(listed.as_array().unwrap().len(), 1, "{args:?}");
    }
    json(&run(reef(&daemon), &["repo", "ls"]).await);
    json(&run(reef(&daemon), &["store", "ls"]).await);
    for args in [
        &["ws", "cr", "--help"][..],
        &["ws", "new", "--help"],
        &["workspace", "create", "--help"],
        &["ws", "rm", "--help"],
        &["gu", "--short"],
    ] {
        run(reef(&daemon), args).await.assert().success();
    }
    // Ambiguous: release, rm, and run all start with r. clap refuses.
    run(reef(&daemon), &["ws", "r", "--help"])
        .await
        .assert()
        .code(2);
    json(&run(reef(&daemon), &["ws", "rm", id]).await);
}

#[test]
fn reef_output_env_sets_the_default() {
    let tmp = short_tempdir();
    let state = tmp.path().join("state");
    let with = |value: &str, args: &[&str]| {
        reef_in(&state)
            .env("REEF_OUTPUT", value)
            .arg("--no-autostart")
            .args(args)
            .output()
            .unwrap()
    };
    // Piped stdout defaults to JSON; REEF_OUTPUT=text overrides that.
    let output = with("text", &["daemon", "status"]);
    output.clone().assert().code(6);
    assert_eq!(stdout(&output), "");
    let output = with("json", &["daemon", "status"]);
    failed(&output, 6, "unavailable");
    // A usage error, read before clap has parsed anything.
    let output = with("text", &["ws"]);
    output.clone().assert().code(2);
    assert_eq!(stdout(&output), "");
    // -o beats REEF_OUTPUT.
    let output = with("text", &["-o", "json", "daemon", "status"]);
    failed(&output, 6, "unavailable");
    // Brief errors are the same object, compact; `-o json` beats it.
    let output = with("brief", &["daemon", "status"]);
    failed(&output, 6, "unavailable");
    assert_eq!(stdout(&output).lines().count(), 1, "{}", stdout(&output));
    let output = with("brief", &["-o", "json", "daemon", "status"]);
    failed(&output, 6, "unavailable");
    assert!(stdout(&output).lines().count() > 1, "{}", stdout(&output));
    // The guide is text unless JSON is asked for, by either.
    let value = json(&with("json", &["guide"]));
    assert!(value["guide"].is_string(), "{value}");
    let output = with("json", &["-o", "text", "guide"]);
    assert!(stdout(&output).starts_with("# Reef"));
}

#[tokio::test(flavor = "multi_thread")]
async fn ws_list_limit_and_truncated() {
    let (daemon, repo) = with_repo().await;
    let mut ids = Vec::new();
    for _ in 0..3 {
        ids.push(
            create(&daemon, &repo).await["id"]
                .as_str()
                .unwrap()
                .to_owned(),
        );
    }
    let output = run(reef(&daemon), &["ws", "list", "--limit", "2"]).await;
    let listed = json(&output);
    let listed: Vec<&str> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|ws| ws["id"].as_str().unwrap())
        .collect();
    assert_eq!(listed, [ids[2].as_str(), ids[1].as_str()], "newest first");
    assert_eq!(
        stderr(&output),
        "reef: showing the newest 2 of 3 workspaces; --limit 0 shows all\n"
    );
    let all = json(&run(reef(&daemon), &["ws", "list", "--limit", "0"]).await);
    assert_eq!(all.as_array().unwrap().len(), 3);
    let quiet = run(reef(&daemon), &["-q", "ws", "list", "--limit", "1"]).await;
    assert_eq!(json(&quiet).as_array().unwrap().len(), 1);
    assert_eq!(stderr(&quiet), "");
    let output = run(reef(&daemon), &["ws", "list"]).await;
    assert_eq!(json(&output).as_array().unwrap().len(), 3);
    assert_eq!(stderr(&output), "");
}

/// Every `reef` invocation in `docs/quickstart.md` (R1.24), in its `sh`
/// blocks and in inline code elsewhere: its first two words name a command
/// `reef --help` knows, and each flag it passes is in that command's help.
/// Removing or renaming a command or flag the quickstart uses fails here;
/// the page must change with it.
#[test]
fn quickstart_commands_exist() {
    let page = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/quickstart.md");
    let text = std::fs::read_to_string(&page).unwrap();
    // Shell lines from `sh` blocks, and `reef ...` code spans outside blocks.
    let mut commands: Vec<String> = Vec::new();
    let mut fence: Option<&str> = None;
    for line in text.lines() {
        if let Some(info) = line.strip_prefix("```") {
            fence = if fence.is_some() { None } else { Some(info) };
            continue;
        }
        match fence {
            Some("sh") => commands.push(line.to_owned()),
            Some(_) => {}
            None => commands.extend(
                line.split('`')
                    .skip(1)
                    .step_by(2)
                    .filter(|span| *span == "reef" || span.starts_with("reef "))
                    .map(str::to_owned),
            ),
        }
    }
    let mut checked = 0;
    for line in &commands {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        for (at, token) in tokens.iter().enumerate() {
            if *token != "reef" && !token.ends_with("(reef") {
                continue;
            }
            // Its arguments, up to the end of the command; `--remote NAME`
            // before the command chooses a daemon (R2.08), not a flag of it.
            let rest = match tokens.get(at + 1) {
                Some(&"--remote") => &tokens[(at + 3).min(tokens.len())..],
                _ => &tokens[at + 1..],
            };
            let args: Vec<&str> = rest
                .iter()
                .copied()
                .take_while(|arg| {
                    !matches!(*arg, "&&" | "||" | "|" | ";" | "--") && !arg.starts_with(')')
                })
                .collect();
            let words: Vec<&str> = args
                .iter()
                .copied()
                .take_while(|arg| !arg.starts_with('-') && !arg.starts_with('<'))
                .take(3)
                .collect();
            // `--help-all`: global options are hidden from `--help` (#122).
            let mut help = reef_in(Path::new("/nonexistent"));
            help.args(&words).arg("--help-all");
            let output = help.output().unwrap();
            let shown = stdout(&output);
            assert!(
                output.status.success(),
                "`reef {}` in the quickstart is not a command:\n{line}\n{}",
                words.join(" "),
                stderr(&output)
            );
            for flag in args.iter().filter(|arg| arg.starts_with("--")) {
                let flag = flag.split('=').next().unwrap_or(flag);
                assert!(
                    shown.contains(flag),
                    "`reef {}` has no {flag}, which the quickstart passes:\n{line}",
                    words.join(" ")
                );
            }
            checked += 1;
        }
    }
    assert!(
        checked >= 12,
        "only {checked} reef invocations found in {}",
        page.display()
    );
}

/// R2.02: `--new-on` and `--change` take a jj revset naming one commit; a
/// divergent change names two, which is `invalid_argument` (exit 2) with
/// reason `AMBIGUOUS_REVISION`.
#[tokio::test(flavor = "multi_thread")]
async fn ws_create_takes_a_revset() {
    let (daemon, repo) = with_repo().await;
    let first = create(&daemon, &repo).await;
    let change = first["change_id"].as_str().unwrap();
    let get = async |revision: String| {
        daemon
            .client
            .get_change(reef_api::v1::GetChangeRequest {
                repo: repo.id.clone(),
                revision,
                ..reef_api::v1::GetChangeRequest::default()
            })
            .await
            .unwrap()
            .change
            .unwrap()
    };
    let root_checkout = get("default@".to_owned()).await.commit_id;

    // The parent of the first workspace's change.
    let parent = format!("{change}-");
    let value = json(
        &run(
            reef(&daemon),
            &[
                "ws", "create", "--repo", &repo.id, "--new-on", &parent, "-o", "json",
            ],
        )
        .await,
    );
    let below = get(format!("{}-", value["commit_id"].as_str().unwrap())).await;
    assert_eq!(below.commit_id, root_checkout);

    // Two workspaces on one change, both edited: the change is divergent.
    let second = json(
        &run(
            reef(&daemon),
            &[
                "ws", "create", "--repo", &repo.id, "--change", change, "-o", "json",
            ],
        )
        .await,
    );
    for (ws, file) in [(&first, "a.txt"), (&second, "b.txt")] {
        let path = Path::new(ws["path"].as_str().unwrap());
        std::fs::write(path.join(file), "edit\n").unwrap();
        daemon
            .client
            .snapshot_workspace("", ws["id"].as_str().unwrap(), "")
            .await
            .unwrap();
    }
    let output = run(
        reef(&daemon),
        &[
            "ws", "create", "--repo", &repo.id, "--change", change, "-o", "json",
        ],
    )
    .await;
    failed(&output, 2, "invalid_argument");
    let value: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(value["error"]["reason"], "AMBIGUOUS_REVISION", "{value}");
    assert!(
        value["error"]["hint"]
            .as_str()
            .unwrap()
            .contains("commit id"),
        "{value}"
    );
    daemon.stop().await;
}

/// The files at the top of `root`, by name, not hidden.
fn top_files(root: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.file_type().unwrap().is_file())
        .map(|entry| entry.file_name().into_string().unwrap())
        .filter(|name| !name.starts_with('.'))
        .collect();
    names.sort();
    names
}

/// The one listed workspace with `id`.
fn listed<'a>(list: &'a Value, id: &str) -> &'a Value {
    list.as_array()
        .unwrap()
        .iter()
        .find(|ws| ws["id"] == id)
        .unwrap_or_else(|| panic!("{id} not in {list}"))
}

// #114 test 13
#[tokio::test(flavor = "multi_thread")]
async fn ws_list_counts_changed_files() {
    let (daemon, repo) = with_repo().await;
    let busy = create(&daemon, &repo).await;
    let busy_id = busy["id"].as_str().unwrap();
    let fresh = create(&daemon, &repo).await;
    let fresh_id = fresh["id"].as_str().unwrap();
    let root = PathBuf::from(busy["path"].as_str().unwrap());
    let files = top_files(&root);
    std::fs::write(root.join(&files[0]), "modified\n").unwrap();
    std::fs::remove_file(root.join(&files[1])).unwrap();
    std::fs::write(root.join("added.txt"), "added\n").unwrap();
    json(&run(reef(&daemon), &["ws", "snapshot", busy_id]).await);

    let list = json(&run(reef(&daemon), &["ws", "list"]).await);
    assert_eq!(listed(&list, busy_id)["changed_file_count"], 3, "{list}");
    assert_eq!(listed(&list, fresh_id)["changed_file_count"], 0, "{list}");
    let full = json(&run(reef(&daemon), &["-o", "json", "ws", "list"]).await);
    assert_eq!(listed(&full, busy_id)["changed_file_count"], 3, "{full}");
    let output = run(reef(&daemon), &["-o", "text", "ws", "list"]).await;
    let text = stdout(&output);
    let row = text.lines().find(|line| line.starts_with(busy_id)).unwrap();
    assert_eq!(row.split_whitespace().nth(3), Some("3"), "{text}");

    json(&run(reef(&daemon), &["ws", "release", fresh_id]).await);
    let all = json(&run(reef(&daemon), &["ws", "list", "--all"]).await);
    assert!(
        listed(&all, fresh_id).get("changed_file_count").is_none(),
        "{all}"
    );
    assert_eq!(listed(&all, fresh_id)["state"], "released", "{all}");
    let all = json(&run(reef(&daemon), &["-o", "json", "ws", "list", "--all"]).await);
    assert_eq!(listed(&all, fresh_id)["changed_file_count"], Value::Null);
    let output = run(reef(&daemon), &["-o", "text", "ws", "list", "--all"]).await;
    let text = stdout(&output);
    let row = text
        .lines()
        .find(|line| line.starts_with(fresh_id))
        .unwrap();
    assert_eq!(row.split_whitespace().nth(3), Some("-"), "{text}");
}

// #114 test 14
#[tokio::test(flavor = "multi_thread")]
async fn ws_list_brief_names_the_repository_when_several() {
    let (daemon, repo) = with_repo().await;
    let root = daemon.tmp.path().join("second");
    let at = root.clone();
    tokio::task::spawn_blocking(move || init_synthetic_repo(&at, Preset::Small))
        .await
        .unwrap();
    let registered = json(&run(reef(&daemon), &["repo", "register", root.to_str().unwrap()]).await);
    let second = registered["id"].as_str().unwrap();
    create(&daemon, &repo).await;
    json(&run(reef(&daemon), &["ws", "create", "--repo", second]).await);

    let list = json(&run(reef(&daemon), &["ws", "list"]).await);
    let repos: Vec<&str> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|ws| ws["repo_id"].as_str().unwrap())
        .collect();
    assert_eq!(repos.len(), 2, "{list}");
    assert!(
        repos.contains(&repo.id.as_str()) && repos.contains(&second),
        "{list}"
    );
    let one = json(&run(reef(&daemon), &["ws", "list", "--repo", second]).await);
    assert_eq!(one.as_array().unwrap().len(), 1, "{one}");
    assert!(one[0].get("repo_id").is_none(), "{one}");
}

/// #271 tests 19 and 20: `reef ws env` prints the build limit's variables
/// as `export` lines a shell round-trips, and as an object in JSON;
/// outside a workspace without one named it is `not_found` with a `next`.
/// `daemon status` has the `build` object and line.
#[tokio::test(flavor = "multi_thread")]
async fn ws_env_and_build_status() {
    let (daemon, repo) = with_repo().await;
    let ws = create(&daemon, &repo).await;
    let id = ws["id"].as_str().unwrap();
    let clean = || {
        let mut command = reef(&daemon);
        for name in [
            "CARGO_MAKEFLAGS",
            "MAKEFLAGS",
            "MFLAGS",
            "CARGO_BUILD_JOBS",
            "RUST_TEST_THREADS",
            "NEXTEST_TEST_THREADS",
            "GOFLAGS",
        ] {
            command.env_remove(name);
        }
        command
    };
    let value = json(&run(clean(), &["-o", "json", "ws", "env", id]).await);
    let fifo = daemon.state_dir().join("build").join("jobserver");
    assert_eq!(value["jobserver"], fifo.display().to_string(), "{value}");
    assert_eq!(value["nice"], 10);
    assert_eq!(value["jobserver_skip"], Value::Null);
    let flags = value["variables"]["CARGO_MAKEFLAGS"].as_str().unwrap();
    assert!(flags.ends_with("build/jobserver"), "{value}");

    // Text is `export` lines that a shell's eval round-trips.
    let output = run(clean(), &["-o", "text", "ws", "env", id]).await;
    let text = stdout(&output);
    assert!(
        text.lines().all(|line| line.starts_with("export ")),
        "{text}"
    );
    let round_trip = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!("{text}\necho \"$CARGO_MAKEFLAGS\""))
        .output()
        .unwrap();
    assert_eq!(stdout(&round_trip).trim_end(), flags);

    // Inside the workspace, no argument needed; outside, not_found.
    let mut inside = clean();
    inside.current_dir(ws["path"].as_str().unwrap());
    let here = json(&run(inside, &["-o", "json", "ws", "env"]).await);
    assert_eq!(here["variables"], value["variables"]);
    let mut outside = clean();
    outside.current_dir(daemon.state_dir());
    let output = run(outside, &["-o", "json", "ws", "env"]).await;
    assert!(!output.status.success());

    let status = json(&run(reef(&daemon), &["-o", "json", "daemon", "status"]).await);
    assert_eq!(status["build"]["enabled"], true, "{status}");
    assert_eq!(status["build"]["jobserver"], fifo.display().to_string());
    let output = run(reef(&daemon), &["-o", "text", "daemon", "status"]).await;
    assert!(stdout(&output).contains("build:"), "{}", stdout(&output));
}

/// #272: the disk level shows only when it is not `ok`; the figures always
/// show where they are asked for; a create below the floor is refused with
/// `next`.
#[tokio::test(flavor = "multi_thread")]
async fn disk_shown_only_when_not_ok() {
    // The default floor, which TestDaemon turns off.
    let (daemon, repo) = TestDaemon::with_synthetic_repo_and(Preset::Small, |config| {
        config.file.disk.floor = reef_daemon::config::DiskAmount::Auto;
    })
    .await;
    let disk = daemon.handle.state().manager.disk();
    // Plenty free, whatever the machine has.
    disk.set_free_for_tests(Some(1 << 43));
    let created = create(&daemon, &repo).await;
    let id = created["id"].as_str().unwrap().to_owned();
    let path = PathBuf::from(created["path"].as_str().unwrap());

    // Ok: nothing about the disk where agents look every turn.
    let here = json(&run(reef_at(&daemon, &path), &["here"]).await);
    assert!(
        here.get("disk").is_none() && here.get("disk_status").is_none(),
        "{here}"
    );
    let output = run(reef(&daemon), &["ws", "list"]).await;
    output.clone().assert().success();
    assert!(!stdout(&output).contains("\"disk\""), "{}", stdout(&output));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("reef: disk"));
    let full = json(&run(reef(&daemon), &["ws", "list", "-o", "json"]).await);
    assert!(full[0]["disk"]["tracked_bytes"].is_u64(), "{full}");
    let table = stdout(&run(reef(&daemon), &["ws", "list", "-o", "text"]).await);
    assert!(table.lines().next().unwrap().contains(" DISK "), "{table}");
    let inspect = stdout(&run(reef(&daemon), &["ws", "inspect", &id, "-o", "text"]).await);
    assert!(inspect.contains("\ndisk:"), "{inspect}");
    let status = json(&run(reef(&daemon), &["daemon", "status", "-o", "json"]).await);
    assert_eq!(status["disk"]["level"], "ok", "{status}");
    let status = stdout(&run(reef(&daemon), &["daemon", "status", "-o", "text"]).await);
    assert!(
        status.contains("\ndisk:") && status.contains("floor"),
        "{status}"
    );

    // Low.
    disk.set_free_for_tests(Some(1 << 20));
    let here = json(&run(reef_at(&daemon, &path), &["here"]).await);
    assert_eq!(here["disk_status"]["level"], "low", "{here}");
    assert!(here["disk"].is_object(), "{here}");
    assert!(
        here["hint"]
            .as_str()
            .unwrap()
            .starts_with("The disk is nearly full"),
        "{here}"
    );
    // The only workspace is held (its lease is fresh): nothing idle.
    assert_eq!(here["next"], serde_json::json!(["reef", "ws", "list"]));
    let text = stdout(&run(reef_at(&daemon, &path), &["-o", "text", "here"]).await);
    assert!(text.lines().count() <= 12, "{text}");
    assert!(
        text.contains("\ndisk:          low, 1.0 MiB free"),
        "{text}"
    );
    let output = run(reef(&daemon), &["ws", "list"]).await;
    output.clone().assert().success();
    assert!(
        stdout(&output).contains("\"disk\":{"),
        "{}",
        stdout(&output)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("reef: disk low: 1.0 MiB free"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let output = run(reef(&daemon), &["ws", "create", "--repo", &repo.id]).await;
    failed(&output, 5, "conflict");
    let refused: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(refused["error"]["reason"], "DISK_SPACE_LOW", "{refused}");
    assert_eq!(next_of(&output), ["reef", "ws", "list"]);
}

/// R3.21 test 18: `reef propose` and `reef land` declare `agent` when the
/// environment names a coding agent (R3.44's harness table, `AI_AGENT`) and
/// no agent name is set, so a harness agent without `REEF_AGENT` is not
/// recorded as a person; `--actor human` declares a person, and with no
/// harness the default is a person.
#[tokio::test(flavor = "multi_thread")]
async fn land_and_propose_declare_agent_under_a_harness() {
    let (daemon, repo) = with_repo().await;
    common::set_main_with_policy(&repo.root);
    for (index, (harness, actor, expected)) in [
        (true, None, "agent"),
        (true, Some("human"), "human"),
        (false, None, "human"),
    ]
    .into_iter()
    .enumerate()
    {
        let created = json(
            &run(
                reef(&daemon),
                &["ws", "create", "--repo", &repo.id, "--new-on", "main"],
            )
            .await,
        );
        let path = PathBuf::from(created["path"].as_str().unwrap());
        std::fs::write(path.join(format!("edit-{index}.txt")), "edit\n").unwrap();
        let in_workspace = || {
            let mut command = reef(&daemon);
            command.current_dir(&path);
            if harness {
                command.env("AI_AGENT", "claude-code_2-1-316_agent");
            }
            command
        };
        let mut args = vec!["propose"];
        if let Some(actor) = actor {
            args.extend(["--actor", actor]);
        }
        json(&run(in_workspace(), &args).await);
        let proposal = json(&run(in_workspace(), &["-o", "json", "proposal", "show", "@"]).await);
        assert_eq!(proposal["transitions"][0]["to"], "proposed", "{proposal}");
        assert_eq!(proposal["transitions"][0]["actor"], expected, "{proposal}");

        let mut args = vec!["land", "--no-wait"];
        if let Some(actor) = actor {
            args.extend(["--actor", actor]);
        }
        let landed = json(&run(in_workspace(), &args).await);
        let id = landed["id"].as_str().unwrap().to_owned();
        let shown = json(&run(in_workspace(), &["-o", "json", "landing", "show", &id]).await);
        assert_eq!(shown["actor"], expected, "{shown}");
    }
}

/// R3.37 test 15: `reef explain` names the change behind a line from the
/// repository root, where `@` would fail; its brief keeps the subject and
/// drops the author; neither or both modes is a usage error.
#[tokio::test(flavor = "multi_thread")]
async fn explain_cli() {
    let (daemon, repo) = with_repo().await;
    common::set_main_files(
        &repo.root,
        &[
            (
                "reef-policy.toml",
                "version = 1\n\n[owners]\nidentities = [\"alice\"]\n\n[landing]\nchecks = \"proposal\"\n",
            ),
            ("lib.py", "def parse(x):\n    return x\n"),
        ],
    );
    let created = json(
        &run(
            reef(&daemon),
            &["ws", "create", "--repo", &repo.id, "--new-on", "main"],
        )
        .await,
    );
    let path = PathBuf::from(created["path"].as_str().unwrap());
    std::fs::write(path.join("lib.py"), "def parse(x):\n    return x.strip()\n").unwrap();
    let in_workspace = || {
        let mut command = reef(&daemon);
        command.current_dir(&path);
        command
    };
    json(&run(in_workspace(), &["describe", "-m", "strip x"]).await);
    json(&run(in_workspace(), &["propose"]).await);
    json(&run(in_workspace(), &["land", "--wait", "60s"]).await);

    // From the repository root: no workspace, so `trunk()`.
    let explained = json(
        &run(
            reef_at(&daemon, &repo.root),
            &["explain", "lib.py", "--lines", "2", "-o", "json"],
        )
        .await,
    );
    let change = &explained["changes"][0];
    assert_eq!(change["subject"], "strip x", "{explained}");
    assert_eq!(change["outcome"], "landed", "{explained}");
    let brief = json(
        &run(
            reef_at(&daemon, &repo.root),
            &["explain", "lib.py", "--lines", "2", "-o", "brief"],
        )
        .await,
    );
    assert_eq!(brief["changes"][0]["subject"], "strip x", "{brief}");
    assert!(brief["changes"][0].get("author").is_none(), "{brief}");

    let alone = run(reef(&daemon), &["explain"]).await;
    failed(&alone, 2, "invalid_argument");
    assert!(
        stderr(&alone).contains("give a file, or --symbol"),
        "{}",
        stderr(&alone)
    );
    let both = run(reef(&daemon), &["explain", "lib.py", "--symbol", "f"]).await;
    assert_eq!(both.status.code(), Some(2), "{}", stderr(&both));
}

/// #424's tests 9: W1 (alice) with `x.txt` = `v1`, described, and W2 (bob)
/// built on W1's commit, both as CLI paths and ids.
async fn moved_workspaces(
    daemon: &TestDaemon,
    repo: &SyntheticRepo,
) -> (PathBuf, PathBuf, String, String) {
    use reef_api::v1::{CreateWorkspaceRequest, DescribeChangeRequest, GetWorkspaceRequest};
    let client = &daemon.client;
    let mut w1 = client
        .create_workspace(CreateWorkspaceRequest {
            repo: repo.id.clone(),
            owner: "alice@host".to_owned(),
            ..CreateWorkspaceRequest::default()
        })
        .await
        .unwrap()
        .workspace
        .unwrap();
    std::fs::write(Path::new(&w1.path).join("x.txt"), "v1\n").unwrap();
    client
        .snapshot_workspace(&repo.id, &w1.id, "")
        .await
        .unwrap();
    client
        .describe_change(DescribeChangeRequest {
            repo: repo.id.clone(),
            workspace: w1.id.clone(),
            revision: "@".to_owned(),
            description: "pushed change".to_owned(),
            ..DescribeChangeRequest::default()
        })
        .await
        .unwrap();
    w1 = client
        .get_workspace(GetWorkspaceRequest {
            workspace: w1.id.clone(),
            ..GetWorkspaceRequest::default()
        })
        .await
        .unwrap()
        .workspace
        .unwrap();
    let w2 = client
        .create_workspace(CreateWorkspaceRequest {
            repo: repo.id.clone(),
            owner: "bob@host".to_owned(),
            start: Some(reef_api::v1::create_workspace_request::Start::NewOn(
                w1.commit_id.clone(),
            )),
            ..CreateWorkspaceRequest::default()
        })
        .await
        .unwrap()
        .workspace
        .unwrap();
    std::fs::write(Path::new(&w2.path).join("b.txt"), "b\n").unwrap();
    client
        .snapshot_workspace(&repo.id, &w2.id, "")
        .await
        .unwrap();
    (
        PathBuf::from(&w1.path),
        PathBuf::from(&w2.path),
        w1.id,
        w2.id,
    )
}

/// #424: `reef here` in the moved workspace names who moved its change, how
/// often, and the diff that shows what changed under it.
#[tokio::test(flavor = "multi_thread")]
async fn here_prints_who_moved_the_change_below() {
    let (daemon, repo) = with_repo().await;
    let (w1, w2, w1_id, _) = moved_workspaces(&daemon, &repo).await;
    std::fs::write(w1.join("x.txt"), "v2\n").unwrap();
    daemon
        .client
        .snapshot_workspace(&repo.id, &w1_id, "")
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let here = json(&run(reef_at(&daemon, &w2), &["here"]).await);
        if here["hint"]
            .as_str()
            .unwrap_or_default()
            .contains("moved this change")
        {
            let hint = here["hint"].as_str().unwrap();
            assert!(hint.contains(&w1_id), "{hint}");
            assert!(hint.contains("alice@host"), "{hint}");
            assert!(
                hint.contains("reef diff --from") && hint.contains("--summary"),
                "{hint}"
            );
            assert_eq!(std::fs::read_to_string(w2.join("x.txt")).unwrap(), "v2\n");
            // `reef status` prints it as a line.
            let status = stdout(&run(reef_at(&daemon, &w2), &["-o", "text", "status"]).await);
            assert!(status.contains("Base moved: Workspace "), "{status}");
            assert!(status.contains(&w1_id), "{status}");
            break;
        }
        assert!(Instant::now() < deadline, "W2's hint: {here}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// #424: `reef abandon` names the workspaces it moved, and `reef here` in
/// the writer names who is built on its change.
#[tokio::test(flavor = "multi_thread")]
async fn abandon_prints_the_workspaces_it_moved() {
    let (daemon, repo) = with_repo().await;
    let (w1, _, _, w2_id) = moved_workspaces(&daemon, &repo).await;
    let output = run(reef_at(&daemon, &w1), &["-o", "text", "abandon", "@"]).await;
    output.clone().assert().success();
    let text = stderr(&output);
    assert!(text.contains("moved workspace"), "{text}");
    assert!(
        text.contains(&w2_id.chars().take(12).collect::<String>()),
        "{text}"
    );
    assert!(text.contains("bob@host"), "{text}");
    assert!(text.contains(" from ") && text.contains(" to "), "{text}");
    // The JSON carries them too.
    let (daemon, repo) = with_repo().await;
    let (w1, _, _, w2_id) = moved_workspaces(&daemon, &repo).await;
    let value = json(&run(reef_at(&daemon, &w1), &["-o", "json", "abandon", "@"]).await);
    let moved = value["moved_workspaces"].as_array().unwrap();
    assert_eq!(moved.len(), 1, "{value}");
    assert_eq!(moved[0]["id"], w2_id.as_str(), "{value}");
    assert_eq!(moved[0]["owner"], "bob@host");
    assert!(moved[0]["from_commit_id"].is_string(), "{value}");
}

/// #531: `reef describe` names the workspaces it moved, in text and JSON.
#[tokio::test(flavor = "multi_thread")]
async fn describe_prints_the_workspaces_it_moved() {
    let (daemon, repo) = with_repo().await;
    let (w1, _, _, w2_id) = moved_workspaces(&daemon, &repo).await;
    let output = run(
        reef_at(&daemon, &w1),
        &["-o", "text", "describe", "-m", "described again"],
    )
    .await;
    output.clone().assert().success();
    let text = stderr(&output);
    assert!(text.contains("moved workspace"), "{text}");
    assert!(
        text.contains(&w2_id.chars().take(12).collect::<String>()),
        "{text}"
    );
    assert!(text.contains("bob@host"), "{text}");
    assert!(text.contains(" from ") && text.contains(" to "), "{text}");
    // The JSON carries them too.
    let (daemon, repo) = with_repo().await;
    let (w1, _, _, w2_id) = moved_workspaces(&daemon, &repo).await;
    let value = json(
        &run(
            reef_at(&daemon, &w1),
            &["-o", "json", "describe", "-m", "described again"],
        )
        .await,
    );
    let moved = value["moved_workspaces"].as_array().unwrap();
    assert_eq!(moved.len(), 1, "{value}");
    assert_eq!(moved[0]["id"], w2_id.as_str(), "{value}");
    assert_eq!(moved[0]["owner"], "bob@host");
    assert!(moved[0]["from_commit_id"].is_string(), "{value}");
}

/// #424: `reef here` in the writer names who is built on its change, before
/// any edit.
#[tokio::test(flavor = "multi_thread")]
async fn here_prints_who_is_built_on_the_change() {
    let (daemon, repo) = with_repo().await;
    let (w1, _, _, w2_id) = moved_workspaces(&daemon, &repo).await;
    let here = json(&run(reef_at(&daemon, &w1), &["here"]).await);
    let hint = here["hint"].as_str().unwrap();
    assert!(hint.contains("Built on this change:"), "{hint}");
    assert!(hint.contains(&w2_id), "{hint}");
    assert!(hint.contains("bob@host"), "{hint}");
    assert_eq!(here["workspaces_above"][0]["id"], w2_id.as_str());
    // `reef status` prints who is built on it as a line.
    let status = stdout(&run(reef_at(&daemon, &w1), &["-o", "text", "status"]).await);
    assert!(status.contains("Built on by: "), "{status}");
    assert!(status.contains(&w2_id), "{status}");
    // #771: and so does the brief one, which a pipe gets.
    let status = json(&run(reef_at(&daemon, &w1), &["status"]).await);
    let row = &status["workspace_status"]["workspace"];
    assert_eq!(row["workspaces_above"][0]["id"], w2_id.as_str(), "{status}");
    assert_eq!(row["workspaces_above"][0]["owner"], "bob@host", "{status}");
    assert_eq!(row["workspaces_above_count"], 1, "{status}");
    assert_eq!(here["workspaces_above_count"], 1, "{here}");
}

/// #738: in a repository whose operation heads are damaged, what a person
/// needs still answers, and says that who is built on their change is not
/// known.
#[tokio::test(flavor = "multi_thread")]
async fn a_damaged_repository_still_answers_and_says_who_is_above_is_unread() {
    const UNREAD: &str = "Could not read who is built on this change.";
    let (daemon, repo) = with_repo().await;
    let (w1, _, w1_id, _) = moved_workspaces(&daemon, &repo).await;
    // An operation head that names no operation.
    let heads = repo.root.join(".jj/repo/op_heads/heads");
    std::fs::write(heads.join("0".repeat(127) + "1"), "").unwrap();
    let says_unread = |value: &Value| {
        assert_eq!(value["workspaces_above_unread"], true, "{value}");
        assert!(value.get("workspaces_above").is_none(), "{value}");
    };

    let here = json(&run(reef_at(&daemon, &w1), &["here"]).await);
    says_unread(&here);
    let hint = here["hint"].as_str().unwrap();
    assert!(hint.contains(UNREAD), "{hint}");

    let inspect = |format| ["-o", format, "ws", "inspect", "--no-snapshot", &w1_id];
    says_unread(&json(&run(reef_at(&daemon, &w1), &inspect("json")).await));
    let text = stdout(&run(reef_at(&daemon, &w1), &inspect("text")).await);
    assert!(text.lines().any(|line| line == UNREAD), "{text}");

    for args in [
        &["-o", "json", "ws", "renew"][..],
        &["-o", "json", "ws", "renew", &w1_id],
        &["-o", "json", "ws", "env"],
    ] {
        json(&run(reef_at(&daemon, &w1), args).await);
    }

    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_reef"));
    for var in CLEARED_ENV {
        command.env_remove(var);
    }
    command
        .env("REEF_STATE_DIR", daemon.state_dir())
        .current_dir(&w1)
        .args(["--no-autostart", "mcp"]);
    let mut mcp = common::mcp::Mcp::start(command).await;
    let got = mcp.ok("get_workspace", serde_json::json!({})).await;
    says_unread(&got);
    let listed = mcp.ok("list_workspaces", serde_json::json!({})).await;
    assert_eq!(
        listed["workspaces"].as_array().unwrap().len(),
        2,
        "{listed}"
    );

    // The plugin's pre-edit hook still declares the edit.
    let event = serde_json::json!({
        "session_id": "s-1",
        "hook_event_name": "PreToolUse",
        "tool_name": "Edit",
        "tool_input": {"file_path": w1.join("x.txt")},
    });
    let mut hook = reef_at(&daemon, &w1);
    hook.write_stdin(event.to_string());
    let edit = [
        "presence",
        "hook",
        "edit",
        "--path-at",
        "/tool_input/file_path",
        "--session-at",
        "/session_id",
    ];
    run(hook, &edit).await.assert().success();
    let watch = [
        "presence", "watch", "--for", "0", "--kind", "editing", "-o", "json",
    ];
    let watched = stdout(&run(reef_at(&daemon, &w1), &watch).await);
    let declared = watched
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["presence"].clone())
        .filter(|presence| presence["by_daemon"] == false)
        .map(|presence| presence["paths"].clone())
        .collect::<Vec<_>>();
    assert_eq!(declared, [serde_json::json!(["x.txt"])], "{watched}");
}

/// Sets a local bookmark from outside the daemon, as `jj bookmark set`
/// would.
fn set_bookmark(root: &Path, name: &str, commit: &str) {
    use jj_lib::backend::CommitId;
    use jj_lib::op_store::RefTarget;
    use jj_lib::ref_name::RefName;
    let repo = common::load_repo(root);
    let mut tx = repo.start_transaction();
    tx.repo_mut().set_local_bookmark_target(
        RefName::new(name),
        RefTarget::normal(CommitId::try_from_hex(commit).unwrap()),
    );
    pollster::block_on(tx.commit("bookmark set")).unwrap();
}

/// Lands `x.txt` then `y.txt` on `main` through the CLI; their `reef show`
/// answers, newest second.
async fn land_two_on_main(daemon: &TestDaemon, repo: &SyntheticRepo) -> (Value, Value) {
    common::set_main_with_policy(&repo.root);
    let mut landed = Vec::new();
    for file in ["x.txt", "y.txt"] {
        let created = json(
            &run(
                reef(daemon),
                &["ws", "create", "--repo", &repo.id, "--new-on", "main"],
            )
            .await,
        );
        let path = PathBuf::from(created["path"].as_str().unwrap());
        std::fs::write(path.join(file), "landed\n").unwrap();
        let in_workspace = || {
            let mut command = reef(daemon);
            command.current_dir(&path);
            command
        };
        json(&run(in_workspace(), &["propose"]).await);
        json(&run(in_workspace(), &["land", "--wait", "60s"]).await);
        landed.push(json(
            &run(reef_at(daemon, &repo.root), &["-o", "json", "show", "main"]).await,
        ));
    }
    let y = landed.pop().unwrap();
    let x = landed.pop().unwrap();
    (x, y)
}

/// Sets `name` on `y` and checks `reef revert <name>` refuses it as an id
/// prefix of `x`, naming both.
async fn revert_bookmark_is_refused(
    daemon: &TestDaemon,
    repo: &SyntheticRepo,
    x: &Value,
    y: &Value,
    name: &str,
) {
    let x_commit = x["commit_id"].as_str().unwrap();
    let y_commit = y["commit_id"].as_str().unwrap();
    set_bookmark(&repo.root, name, y_commit);
    let output = run(
        reef_at(daemon, &repo.root),
        &["revert", name, "--to", "main", "--propose"],
    )
    .await;
    let message = failed(&output, 2, "invalid_argument");
    assert!(message.contains(&x_commit[..12]), "{message}");
    assert!(message.contains(&y_commit[..12]), "{message}");
    assert!(message.contains("change"), "{message}");
}

/// #536: `reef revert` refuses a bookmark named like a prefix of a different
/// change's id, as it does for a commit-id prefix, instead of reverting what
/// the name points at.
#[tokio::test(flavor = "multi_thread")]
async fn revert_refuses_a_bookmark_named_like_a_change_prefix() {
    let (daemon, repo) = with_repo().await;
    let (x, y) = land_two_on_main(&daemon, &repo).await;
    let reverse = x["change_id_reverse_hex"].as_str().unwrap();
    revert_bookmark_is_refused(&daemon, &repo, &x, &y, &reverse[..4]).await;
}

/// #536 review: jj accepts uppercase reverse hex too.
#[tokio::test(flavor = "multi_thread")]
async fn revert_refuses_an_uppercase_reverse_hex_bookmark_name() {
    let (daemon, repo) = with_repo().await;
    let (x, y) = land_two_on_main(&daemon, &repo).await;
    let reverse = x["change_id_reverse_hex"].as_str().unwrap();
    let name = reverse[..4].to_ascii_uppercase();
    revert_bookmark_is_refused(&daemon, &repo, &x, &y, &name).await;
}

/// #536 review: Reef's resolver also reads a change id prefix in hex.
#[tokio::test(flavor = "multi_thread")]
async fn revert_refuses_a_hex_change_id_bookmark_name() {
    let (daemon, repo) = with_repo().await;
    let (x, y) = land_two_on_main(&daemon, &repo).await;
    let hex = x["change_id"].as_str().unwrap();
    revert_bookmark_is_refused(&daemon, &repo, &x, &y, &hex[..8]).await;
}

/// #536 review: `<prefix>/<n>` names the nth commit of a change.
#[tokio::test(flavor = "multi_thread")]
async fn revert_refuses_an_offset_change_id_bookmark_name() {
    let (daemon, repo) = with_repo().await;
    let (x, y) = land_two_on_main(&daemon, &repo).await;
    let reverse = x["change_id_reverse_hex"].as_str().unwrap();
    let name = format!("{}/0", &reverse[..4]);
    revert_bookmark_is_refused(&daemon, &repo, &x, &y, &name).await;
}

/// #536 review round 2: jj counts a landed change's hidden pre-land commit
/// at offset 1.
#[tokio::test(flavor = "multi_thread")]
async fn revert_refuses_a_second_commit_offset_bookmark_name() {
    let (daemon, repo) = with_repo().await;
    let (x, y) = land_two_on_main(&daemon, &repo).await;
    let reverse = x["change_id_reverse_hex"].as_str().unwrap();
    let name = format!("{}/1", &reverse[..4]);
    revert_bookmark_is_refused(&daemon, &repo, &x, &y, &name).await;
}

/// A workspace on `main` with `file` written and proposed.
async fn proposed_cli_workspace(daemon: &TestDaemon, repo: &SyntheticRepo, file: &str) -> PathBuf {
    let created = json(
        &run(
            reef(daemon),
            &["ws", "create", "--repo", &repo.id, "--new-on", "main"],
        )
        .await,
    );
    let path = PathBuf::from(created["path"].as_str().unwrap());
    std::fs::write(path.join(file), "landed\n").unwrap();
    let mut propose = reef(daemon);
    propose.current_dir(&path);
    json(&run(propose, &["propose"]).await);
    path
}

/// R4.01 PR 1 test 7: every `reef land` invocation sends a request id of its
/// own, and `--request-id` sends the caller's, so repeating it returns the
/// first landing instead of judging the revision again.
#[tokio::test(flavor = "multi_thread")]
async fn land_sends_one_request_id_per_invocation() {
    let (daemon, repo) = with_repo().await;
    common::set_main_with_policy(&repo.root);
    let w1 = proposed_cli_workspace(&daemon, &repo, "x.txt").await;
    let mut land = reef(&daemon);
    land.current_dir(&w1);
    let first = json(&run(land, &["-o", "json", "land", "--wait", "60s"]).await);
    let landing = first["id"].as_str().unwrap().to_owned();
    assert_eq!(first["outcome"], "landed", "{first}");
    // First half: one request id reached the daemon, generated for this
    // invocation: 22 base64url characters, and the row names the landing.
    let rows = reef_daemon::testing::landing_requests(daemon.handle.state(), &repo.id);
    assert_eq!(rows.len(), 1, "{rows:?}");
    let generated = rows[0].request_id.clone();
    assert_eq!(generated.len(), 22, "{generated:?}");
    assert!(
        generated
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'),
        "{generated:?}"
    );
    assert_eq!(rows[0].caller, "");
    assert_eq!(rows[0].landing_id, landing);

    // The same invocation again, on the workspace's new empty change: a new
    // request id, so `@` is judged anew and refused as not proposed. (With
    // one id across invocations it would return the first landing.)
    let mut again = reef(&daemon);
    again.current_dir(&w1);
    let repeat = run(again, &["-o", "json", "land", "--wait", "60s"]).await;
    failed(&repeat, 5, "conflict");
    let refused: Value = serde_json::from_str(&stdout(&repeat)).unwrap();
    assert_eq!(refused["error"]["reason"], "NOT_PROPOSED", "{refused}");
    assert_eq!(
        reef_daemon::testing::landing_requests(daemon.handle.state(), &repo.id).len(),
        1,
        "a refused call records no request row"
    );

    // With `--request-id`, the same id returns the first landing, even
    // though `@` now names another commit.
    let w2 = proposed_cli_workspace(&daemon, &repo, "y.txt").await;
    let explicit = "cli-request-000001";
    let mut first_land = reef(&daemon);
    first_land.current_dir(&w2);
    let landed = json(
        &run(
            first_land,
            &[
                "-o",
                "json",
                "land",
                "--request-id",
                explicit,
                "--wait",
                "60s",
            ],
        )
        .await,
    );
    let landed_id = landed["id"].as_str().unwrap().to_owned();
    assert_eq!(landed["outcome"], "landed", "{landed}");
    assert_ne!(landed_id, landing);
    let rows = reef_daemon::testing::landing_requests(daemon.handle.state(), &repo.id);
    assert_eq!(rows.len(), 2, "{rows:?}");
    let explicit_row = rows
        .iter()
        .find(|row| row.request_id == explicit)
        .unwrap_or_else(|| panic!("no row for {explicit}: {rows:?}"));
    assert_eq!(explicit_row.landing_id, landed_id);
    let mut repeat_land = reef(&daemon);
    repeat_land.current_dir(&w2);
    let same = json(
        &run(
            repeat_land,
            &[
                "-o",
                "json",
                "land",
                "--request-id",
                explicit,
                "--wait",
                "60s",
            ],
        )
        .await,
    );
    assert_eq!(same["id"], landed_id, "{same}");
    assert_eq!(same["outcome"], "landed", "{same}");
    assert_eq!(
        reef_daemon::testing::landing_requests(daemon.handle.state(), &repo.id).len(),
        2,
        "a repeated request id records no second row"
    );
}

/// `daemon` restarted on the repository at `root` moved to the Reef backend. `reef repo
/// migrate` is not built yet (PR 9f), so the test swaps the stores itself.
async fn migrated(daemon: TestDaemon, root: &Path) -> TestDaemon {
    use std::sync::atomic::AtomicBool;

    use reef_daemon::testing::test_settings;
    use reef_lib::jj::migrate::{MigrateOptions, STAGING_DIR, migrate};

    let stopped = daemon.stop_keeping().await;
    let at = root.to_owned();
    tokio::task::spawn_blocking(move || {
        let cancel = AtomicBool::new(false);
        let options = MigrateOptions {
            min_free_bytes: 0,
            cancel: &cancel,
        };
        pollster::block_on(migrate(&at, &test_settings(), options, &mut |_| {})).unwrap();
        std::fs::rename(at.join(".jj/repo"), at.join(".jj/repo.git-backend")).unwrap();
        std::fs::rename(at.join(STAGING_DIR), at.join(".jj/repo")).unwrap();
    })
    .await
    .unwrap();
    stopped.start().await
}

mod resolve {
    use reef_daemon::testing::init_synthetic_repo;

    use super::*;

    /// R4.03 PR 9d-1: on a migrated repository a full git commit id still names its commit,
    /// and the output says it did. A prefix of one names nothing and says why.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_old_id_resolves_from_git() {
        let daemon = TestDaemon::start().await;
        let root = daemon.tmp.path().join("migrated");
        let at = root.clone();
        tokio::task::spawn_blocking(move || init_synthetic_repo(&at, Preset::Small))
            .await
            .unwrap();
        json(&run(reef_at(&daemon, &root), &["repo", "register", "."]).await);
        let before = json(&run(reef_at(&daemon, &root), &["show", "visible_heads()"]).await);
        let old = before["commit_id"].as_str().unwrap().to_owned();
        assert_eq!(old.len(), 40, "{before}");
        assert_eq!(before.get("resolved_from"), None, "{before}");

        let daemon = migrated(daemon, &root).await;

        for output in ["json", "brief"] {
            let shown = json(&run(reef_at(&daemon, &root), &["-o", output, "show", &old]).await);
            assert_eq!(shown["resolved_from"], "git", "{shown}");
            let now = shown["commit_id"].as_str().unwrap();
            assert_eq!(now.len(), 64, "{shown}");
            let again = json(&run(reef_at(&daemon, &root), &["-o", output, "show", now]).await);
            assert_eq!(again.get("resolved_from"), None, "{again}");
        }
        // Said once on stderr, also where the result has no place for it.
        for args in [
            &["-o", "text", "show", &old] as &[&str],
            &["-o", "json", "file", "list", "-r", &old],
        ] {
            let output = run(reef_at(&daemon, &root), args).await;
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            assert_eq!(stderr.matches("git commit id").count(), 1, "{stderr}");
        }
        let output = run(reef_at(&daemon, &root), &["show", "@-"]).await;
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(!stderr.contains("git commit id"), "{stderr}");
        let refused = failed(
            &run(reef_at(&daemon, &root), &["show", &old[..12]]).await,
            3,
            "not_found",
        );
        assert!(refused.contains("resolves only in full"), "{refused}");
        assert!(
            refused.contains("hint: Give all of the old commit id"),
            "{refused}"
        );
    }

    /// R4.03 PR 9d-2: an MCP tool says that a revision it was given was a git commit id, and
    /// an id from before the migration that names nothing says what it is, there and in the
    /// CLI.
    #[tokio::test(flavor = "multi_thread")]
    async fn mcp_says_that_an_id_was_old() {
        let daemon = TestDaemon::start().await;
        let root = daemon.tmp.path().join("migrated");
        let at = root.clone();
        tokio::task::spawn_blocking(move || init_synthetic_repo(&at, Preset::Small))
            .await
            .unwrap();
        json(&run(reef_at(&daemon, &root), &["repo", "register", "."]).await);
        let before = json(&run(reef_at(&daemon, &root), &["show", "visible_heads()"]).await);
        let old = before["commit_id"].as_str().unwrap().to_owned();
        let daemon = migrated(daemon, &root).await;

        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_reef"));
        for var in CLEARED_ENV {
            command.env_remove(var);
        }
        command
            .env("REEF_STATE_DIR", daemon.state_dir())
            .current_dir(&root)
            .args(["--no-autostart", "mcp"]);
        let mut mcp = common::mcp::Mcp::start(command).await;
        let shown = mcp
            .ok("get_change", serde_json::json!({"revision": old}))
            .await;
        assert_eq!(shown["resolved_from"], "git", "{shown}");
        let now = shown["change"]["commit_id"].as_str().unwrap().to_owned();
        assert_eq!(now.len(), 64, "{shown}");
        let again = mcp
            .ok("get_change", serde_json::json!({"revision": now}))
            .await;
        assert_eq!(again.get("resolved_from"), None, "{again}");

        // As long as a git id of this repository, and paired with nothing: a conflicted
        // commit's old id is one.
        let gone = "0123456789".repeat(4);
        let (is_error, refused) = mcp
            .tool("get_change", serde_json::json!({"revision": gone}))
            .await;
        assert!(is_error, "{refused}");
        let message = refused["error"]["message"].as_str().unwrap();
        assert!(
            message.contains("from before the repository moved to Reef"),
            "{refused}"
        );
        let refused = failed(
            &run(reef_at(&daemon, &root), &["show", &gone]).await,
            3,
            "not_found",
        );
        assert!(
            refused.contains("from before the repository moved to Reef"),
            "{refused}"
        );
    }
}

/// R4.16: what a `NOT_EXPORTABLE` refusal says to type gets the change landed.
mod not_exportable {
    use jj_lib::backend::{CommitId, CopyId, MillisSinceEpoch, TreeValue};
    use jj_lib::merged_tree_builder::MergedTreeBuilder;
    use jj_lib::op_store::RefTarget;
    use jj_lib::ref_name::RefName;
    use jj_lib::repo::Repo as _;
    use jj_lib::repo_path::RepoPathBuf;
    use reef_api::v1::{EditFilesRequest, FileDelete, FileEdit, edit_files_request, file_edit};
    use reef_daemon::testing::init_synthetic_repo;

    use super::*;

    /// A daemon whose `[identity]` is named `name`, on a repository migrated to the Reef
    /// backend.
    async fn reef_repository(name: &str) -> (TestDaemon, PathBuf) {
        reef_repository_with(name, |_| {}).await
    }

    /// [`reef_repository`], its git history given more by `before` first.
    async fn reef_repository_with(
        name: &str,
        before: impl FnOnce(&Path) + Send + 'static,
    ) -> (TestDaemon, PathBuf) {
        let name = name.to_owned();
        let daemon = TestDaemon::start_with(|config| {
            config.identity.name = name;
            config.identity.email = "me@example.com".into();
        })
        .await;
        let root = daemon.tmp.path().join("migrated");
        let at = root.clone();
        tokio::task::spawn_blocking(move || {
            init_synthetic_repo(&at, Preset::Small);
            common::set_main_with_policy(&at);
            before(&at);
        })
        .await
        .unwrap();
        json(&run(reef_at(&daemon, &root), &["repo", "register", "."]).await);
        let daemon = migrated(daemon, &root).await;
        (daemon, root)
    }

    /// A new change on `main`, written by `write`, and proposed. Returns its change id and
    /// its workspace.
    async fn proposed(
        daemon: &TestDaemon,
        root: &Path,
        write: impl FnOnce(&Path),
    ) -> (String, PathBuf) {
        let args = ["ws", "create", "--new-on", "main"];
        let created = json(&run(reef_at(daemon, root), &args).await);
        let path = PathBuf::from(created["path"].as_str().unwrap());
        write(&path);
        json(&run(reef_at(daemon, &path), &["describe", "-m", "a change"]).await);
        json(&run(reef_at(daemon, &path), &["propose"]).await);
        let shown = json(&run(reef_at(daemon, &path), &["-o", "json", "show", "@"]).await);
        let change = shown["change_id_reverse_hex"].as_str().unwrap().to_owned();
        (change, path)
    }

    /// `reef land` of `change`, which is refused: the words of the refusal.
    async fn refused(daemon: &TestDaemon, root: &Path, change: &str) -> String {
        let args = ["-o", "json", "land", change, "--wait", "60s"];
        let output = run(reef_at(daemon, root), &args).await;
        let said = format!("{}{}", stdout(&output), stderr(&output));
        assert!(said.contains("NOT_EXPORTABLE"), "{said}");
        stdout(&output)
    }

    /// Types the command the refusal `said` gives that starts with `start`, with `given`
    /// for its placeholder, as a shell reads it.
    async fn typed(daemon: &TestDaemon, root: &Path, said: &str, start: &str, given: &str) {
        let said: Value = serde_json::from_str(said).unwrap();
        let mut commands = Vec::new();
        backticked(&said, start, &mut commands);
        let command = commands
            .first()
            .unwrap_or_else(|| panic!("{start}: {said}"));
        let line = command
            .replace("<new-name>", given)
            .replace("<text>", given);
        let words = std::process::Command::new("sh")
            .args(["-c", &format!("printf '%s\\0' {line}")])
            .output()
            .unwrap();
        let words = String::from_utf8(words.stdout).unwrap();
        let words: Vec<&str> = words.split_terminator('\0').collect();
        assert_eq!(words[0], "reef", "{line}");
        let output = run(reef_at(daemon, root), &words[1..]).await;
        assert!(output.status.success(), "{line}: {}", stderr(&output));
    }

    /// The backticked commands starting with `start` in any string of `value`.
    fn backticked(value: &Value, start: &str, found: &mut Vec<String>) {
        match value {
            Value::String(text) => found.extend(
                text.split('`')
                    .skip(1)
                    .step_by(2)
                    .filter(|part| part.starts_with(start))
                    .map(str::to_owned),
            ),
            Value::Array(values) => values.iter().for_each(|v| backticked(v, start, found)),
            Value::Object(values) => values.values().for_each(|v| backticked(v, start, found)),
            _ => {}
        }
    }

    /// Proposes `change` again and lands it, as the refusal's hint says.
    async fn lands(daemon: &TestDaemon, root: &Path, change: &str) {
        json(&run(reef_at(daemon, root), &["propose", change]).await);
        let args = ["-o", "json", "land", change, "--wait", "60s"];
        let landed = json(&run(reef_at(daemon, root), &args).await);
        assert_eq!(landed["outcome"], "landed", "{landed}");
    }

    /// A `<` in `[identity]`'s name: the refusal names `[identity]`, and correcting it, then
    /// resetting the author, lands the change.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_bad_identity_is_named() {
        let (daemon, root) = reef_repository("Me <me").await;
        let write = |path: &Path| std::fs::write(path.join("new.txt"), "x\n").unwrap();
        let (change, _) = proposed(&daemon, &root, write).await;
        let said = refused(&daemon, &root, &change).await;
        assert!(said.contains("the daemon's `[identity]`"), "{said}");

        let mut daemon = daemon;
        daemon.config.identity.name = "Me".into();
        let daemon = daemon.restart().await;
        typed(&daemon, &root, &said, "reef describe", "").await;
        lands(&daemon, &root, &change).await;
    }

    /// A name git reads as `.git`, and a symlink it reads as `.gitmodules`.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_bad_path_is_renamed_or_removed() {
        let (daemon, root) = reef_repository("Me").await;
        let write = |path: &Path| {
            std::fs::create_dir(path.join("it's here")).unwrap();
            std::fs::write(path.join("it's here/git~1"), "x\n").unwrap();
        };
        let (change, _) = proposed(&daemon, &root, write).await;
        let said = refused(&daemon, &root, &change).await;
        typed(&daemon, &root, &said, "reef ws run", "renamed").await;
        lands(&daemon, &root, &change).await;

        let write = |path: &Path| {
            std::fs::write(path.join("kept.txt"), "x\n").unwrap();
            std::os::unix::fs::symlink("kept.txt", path.join(".gitmodules")).unwrap();
        };
        let (change, _) = proposed(&daemon, &root, write).await;
        let said = refused(&daemon, &root, &change).await;
        typed(&daemon, &root, &said, "reef ws run", "").await;
        lands(&daemon, &root, &change).await;
    }

    /// A commit on `main` made with jj before the migration, under the bookmark `name`: it
    /// adds a file `<name>.txt`, and `entry` if it names a path, as that file where it gives
    /// no value.
    fn from_git(
        root: &Path,
        name: &str,
        entry: Option<(&str, Option<TreeValue>)>,
        millis: i64,
        description: &str,
    ) {
        let repo = common::load_repo(root);
        let mut tx = repo.start_transaction();
        let store = tx.repo().store().clone();
        let main = repo.view().get_local_bookmark(RefName::new("main"));
        let main = main.as_normal().unwrap().clone();
        let parent = pollster::block_on(store.get_commit_async(&main)).unwrap();
        let mut builder = MergedTreeBuilder::new(parent.tree());
        let file = RepoPathBuf::from_internal_string(format!("{name}.txt")).unwrap();
        let id = pollster::block_on(store.write_file(&file, &mut b"x\n".as_slice())).unwrap();
        let plain = TreeValue::File {
            id,
            executable: false,
            copy_id: CopyId::placeholder(),
        };
        builder.set_or_remove(file, Some(plain.clone()));
        if let Some((path, value)) = entry {
            let path = RepoPathBuf::from_internal_string(path).unwrap();
            builder.set_or_remove(path, Some(value.unwrap_or(plain)));
        }
        let tree = pollster::block_on(builder.write_tree()).unwrap();
        let mut author = parent.author().clone();
        author.timestamp.timestamp = MillisSinceEpoch(millis);
        let commit = pollster::block_on(
            tx.repo_mut()
                .new_commit(vec![main], tree)
                .set_author(author)
                .set_description(description)
                .write(),
        )
        .unwrap();
        tx.repo_mut()
            .set_local_bookmark_target(RefName::new(name), RefTarget::normal(commit.id().clone()));
        pollster::block_on(tx.commit("from git")).unwrap();
    }

    /// What git can carry here and a git host refuses: each imported commit is refused, and
    /// lands once what its refusal says is done.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_imported_commit_is_written_again() {
        let now = 1_700_000_000_000;
        let (daemon, root) = reef_repository_with("Me", move |at| {
            from_git(at, "old", None, -1_000, "before 1970\n");
            let none = TreeValue::GitSubmodule(CommitId::new(vec![0; 20]));
            from_git(
                at,
                "module",
                Some(("sub", Some(none))),
                now,
                "a submodule\n",
            );
            from_git(at, "nul", None, now, "a\0b\n");
            from_git(at, "dot", Some(("d/.GIT", None)), now, "a .git\n");
            let some = || TreeValue::GitSubmodule(CommitId::new(vec![7; 20]));
            from_git(
                at,
                "dot-module",
                Some((".git", Some(some()))),
                now,
                "a .git submodule\n",
            );
            from_git(
                at,
                "short-module",
                Some(("git~1", Some(some()))),
                now,
                "a git~1 one\n",
            );
        })
        .await;
        for bookmark in ["old", "nul"] {
            json(&run(reef_at(&daemon, &root), &["propose", bookmark]).await);
            let said = refused(&daemon, &root, bookmark).await;
            typed(&daemon, &root, &said, "reef describe", "again").await;
            lands(&daemon, &root, bookmark).await;
        }

        // No command removes a submodule: the refusal names the tool that does.
        json(&run(reef_at(&daemon, &root), &["propose", "module"]).await);
        let said = refused(&daemon, &root, "module").await;
        assert!(said.contains("with the `edit_files` tool"), "{said}");
        let listed = json(&run(reef_at(&daemon, &root), &["-o", "json", "repo", "list"]).await);
        let listed = listed.get("repositories").unwrap_or(&listed);
        let delete = FileEdit {
            path: "sub".into(),
            action: Some(file_edit::Action::Delete(FileDelete {})),
            ..FileEdit::default()
        };
        let edit = EditFilesRequest {
            repo: listed[0]["id"].as_str().unwrap().to_owned(),
            target: Some(edit_files_request::Target::Revision("module".into())),
            edits: vec![delete],
            ..EditFilesRequest::default()
        };
        daemon.client.edit_files(edit).await.unwrap();
        lands(&daemon, &root, "module").await;

        // Nothing checks out a `.git`, and nothing takes a submodule named as one out: the
        // refusal says how to drop the change.
        for bookmark in ["dot", "dot-module", "short-module"] {
            json(&run(reef_at(&daemon, &root), &["propose", bookmark]).await);
            let said = refused(&daemon, &root, bookmark).await;
            assert!(!said.contains("edit_files"), "{said}");
            typed(&daemon, &root, &said, "reef proposal withdraw", "").await;
            typed(&daemon, &root, &said, "reef abandon", "").await;
        }
    }
}
