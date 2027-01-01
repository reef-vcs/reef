//! `reef init` (R1.27): the brief's tests. Only the registration tests
//! run a [`TestDaemon`]; the rest pass `--no-register`, which never
//! contacts one. `HOME` is always a temporary directory, so `--user` never
//! writes the real user-level skill.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use assert_cmd::assert::OutputAssertExt as _;
use reef_daemon::testing::{
    RegisterHold, TestDaemon, hold_registrations, registrations_reached, test_settings,
};
use reef_lib::jj::{OpKind, OpMeta, Repo};
use serde_json::Value;
use tempfile::TempDir;

/// A git repository with one commit, and a home directory beside it.
struct Fixture {
    tmp: TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        fs::create_dir(&root).unwrap();
        reef_testing::git::init_repo(&root, &[("README", "hello\n")]);
        let root = root.canonicalize().unwrap();
        fs::create_dir(tmp.path().join("home")).unwrap();
        Self { tmp, root }
    }

    fn home(&self) -> PathBuf {
        self.tmp.path().join("home")
    }

    /// `reef --no-autostart` run from the root, against `state`.
    fn reef(&self, state: &Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_reef"));
        for var in [
            "REEF_SOCKET",
            "REEF_CONFIG",
            "REEF_OUTPUT",
            "REEF_WORKSPACE",
            "REEF_AGENT",
            // Each variable in `agents::SIGNS`, by which an agent says it
            // runs `reef init`.
            "CLAUDECODE",
            "OPENCODE",
            // Where agents keep their user-level files.
            "CLAUDE_CONFIG_DIR",
            "CODEX_HOME",
            "XDG_CONFIG_HOME",
        ] {
            command.env_remove(var);
        }
        command
            .env("REEF_STATE_DIR", state)
            .env("HOME", self.home())
            .current_dir(&self.root)
            .arg("--no-autostart");
        command
    }

    /// `reef init --no-register` with `args`, never near a daemon.
    fn init(&self, args: &[&str]) -> Output {
        let state = self.tmp.path().join("no-daemon");
        self.reef(&state)
            .args(["--no-register", "init"])
            .args(args)
            .output()
            .unwrap()
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.root.join(name)).unwrap()
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

/// Stdout as one JSON value, after asserting success.
fn json(output: &Output) -> Value {
    assert!(output.status.success(), "{}", stderr(output));
    serde_json::from_str(&stdout(output)).unwrap_or_else(|e| panic!("{e}: {}", stdout(output)))
}

/// `(path relative to the root, action)` of each file `init` reported.
fn actions(value: &Value, root: &Path) -> Vec<(String, String)> {
    value["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| {
            let path = Path::new(file["path"].as_str().unwrap());
            let path = path.strip_prefix(root).unwrap_or(path);
            (
                path.display().to_string(),
                file["action"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter()
        .map(|(path, action)| ((*path).to_owned(), (*action).to_owned()))
        .collect()
}

/// Every file under `dir`, relative to it, without `.git` and `.jj`.
fn files(dir: &Path) -> Vec<String> {
    fn walk(dir: &Path, root: &Path, out: &mut Vec<String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap();
            if name == ".git" || name == ".jj" {
                continue;
            }
            if path.is_dir() {
                walk(&path, root, out);
            } else {
                out.push(path.strip_prefix(root).unwrap().display().to_string());
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

/// The section between (and including) the marker lines.
fn section(text: &str) -> &str {
    let begin = text.find("<!-- reef:begin v1 -->").unwrap();
    let end = text.find("<!-- reef:end -->").unwrap() + "<!-- reef:end -->".len();
    &text[begin..end]
}

#[tokio::test(flavor = "multi_thread")]
async fn fresh_git_repo_gets_agents_md_only() {
    let daemon = TestDaemon::start().await;
    let repo = Fixture::new();
    let mut command = repo.reef(daemon.state_dir());
    command.arg("init");
    let output = tokio::task::spawn_blocking(move || command.output().unwrap())
        .await
        .unwrap();
    let value = json(&output);
    assert_eq!(value["registered"]["root"], repo.root.to_str().unwrap());
    assert_eq!(value["registered"]["colocated"], true);
    assert_eq!(
        actions(&value, &repo.root),
        pairs(&[("AGENTS.md", "wrote")])
    );
    let text = stderr(&output);
    assert!(text.contains("and initialized jj alongside git"), "{text}");
    assert!(text.contains("files written, not committed"), "{text}");
    assert!(repo.root.join(".jj").is_dir());
    assert_eq!(files(&repo.root), ["AGENTS.md", "README"]);
    let agents = repo.read("AGENTS.md");
    assert!(agents.starts_with("<!-- reef:begin v1 -->\n"), "{agents}");
    assert!(agents.ends_with("<!-- reef:end -->\n"), "{agents}");
    assert!(agents.contains("reef ws run -- <command>"), "{agents}");

    let mut command = repo.reef(daemon.state_dir());
    command.args(["repo", "list"]);
    let listed = tokio::task::spawn_blocking(move || command.output().unwrap())
        .await
        .unwrap();
    let listed = json(&listed);
    assert_eq!(listed.as_array().unwrap().len(), 1, "{listed}");
    assert_eq!(listed[0]["root"], repo.root.to_str().unwrap());

    // Again: registered already, nothing to write, neither said.
    let mut command = repo.reef(daemon.state_dir());
    command.arg("init");
    let output = tokio::task::spawn_blocking(move || command.output().unwrap())
        .await
        .unwrap();
    let value = json(&output);
    assert_eq!(value["registered"]["root"], repo.root.to_str().unwrap());
    assert_eq!(
        actions(&value, &repo.root),
        pairs(&[("AGENTS.md", "unchanged")])
    );
    assert_eq!(stderr(&output), "");
}

/// `reef` with `args` from the root of `repo`, against `daemon`.
async fn reef_at(repo: &Fixture, daemon: &TestDaemon, args: &[&str]) -> Output {
    let mut command = repo.reef(daemon.state_dir());
    command.args(args);
    tokio::task::spawn_blocking(move || command.output().unwrap())
        .await
        .unwrap()
}

/// Runs `with` on the jj repository at `root`, off the test's runtime.
async fn with_jj<T: Send + 'static>(
    root: &Path,
    with: impl AsyncFnOnce(&Path) -> T + Send + 'static,
) -> T {
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || pollster::block_on(with(&root)))
        .await
        .unwrap()
}

/// Gives the git repository at `root` a `.jj` as `jj git init` does: `HEAD`
/// checked out and the refs imported.
async fn jj_git_init(root: &Path) {
    with_jj(root, async |root| {
        let mut repo = Repo::init_in_git_repo(root, &test_settings(), None)
            .await
            .unwrap();
        let meta = OpMeta::new(OpKind::Other, "import git refs");
        repo.import_git_refs(&meta).await.unwrap();
    })
    .await;
}

// A first registration imports nothing into a jj repository that was there
// before, so a `jj` command syncing with git does not stop it.
#[tokio::test(flavor = "multi_thread")]
async fn first_init_of_a_jj_repository_does_not_wait_for_jj() {
    let daemon = TestDaemon::start().await;
    let repo = Fixture::new();
    jj_git_init(&repo.root).await;
    let lock = fs::File::create(repo.root.join(".jj/repo/git_import_export.lock")).unwrap();
    lock.try_lock().unwrap();

    let output = reef_at(&repo, &daemon, &["init"]).await;

    assert_eq!(
        actions(&json(&output), &repo.root),
        pairs(&[("AGENTS.md", "wrote")])
    );
    assert!(repo.read("AGENTS.md").contains("reef ws run"));
}

// A first registration of a jj repository hides no commit; the next hides what
// git no longer reaches, and says so.
#[tokio::test(flavor = "multi_thread")]
async fn first_register_of_a_jj_repository_hides_no_commit() {
    let daemon = TestDaemon::start().await;
    let repo = Fixture::new();
    let root = &repo.root;
    let main = repo.read(".git/refs/heads/main").trim().to_owned();
    let empty = reef_testing::git::raw_tree(root, &[]);
    let blob = reef_testing::git::blob(root, b"of its own\n");
    let other = reef_testing::git::raw_tree(root, &[("100644", b"file", &blob)]);
    let on = |branch: &str, tree: &str, parent: &str| {
        reef_testing::git::commit_tree(root, branch, tree, Some(parent))
    };
    // `back` goes back one commit, and `gone` goes: a commit each to hide.
    let back = on("refs/heads/back", &empty, &main);
    on("refs/heads/back", &empty, &back);
    on("refs/heads/gone", &other, &main);
    jj_git_init(root).await;
    fs::remove_file(root.join(".git/refs/heads/gone")).unwrap();
    repo.write(".git/refs/heads/back", &format!("{back}\n"));
    let op = || {
        with_jj(root, async |root| {
            let repo = Repo::open(root, &test_settings()).await.unwrap();
            repo.op_id()
        })
    };
    let before = op().await;

    let output = reef_at(&repo, &daemon, &["repo", "register"]).await;
    assert_eq!(json(&output)["abandoned_commits"], 0);
    assert!(!stderr(&output).contains("hid"), "{}", stderr(&output));
    assert_eq!(op().await, before);

    let output = reef_at(&repo, &daemon, &["repo", "register"]).await;
    assert_eq!(json(&output)["abandoned_commits"], 2);
    let said = "hid 2 commits that git no longer reaches";
    assert!(stderr(&output).contains(said), "{}", stderr(&output));
}

// What cannot be taken into a new `.jj` does not stop the registration.
#[tokio::test(flavor = "multi_thread")]
async fn first_init_passes_over_a_branch_git_cannot_read() {
    let daemon = TestDaemon::start().await;
    let repo = Fixture::new();
    repo.write(".git/refs/heads/broken", "not a commit\n");

    let output = reef_at(&repo, &daemon, &["init"]).await;

    assert_eq!(
        actions(&json(&output), &repo.root),
        pairs(&[("AGENTS.md", "wrote")])
    );
    assert!(repo.read("AGENTS.md").contains("reef ws run"));
}

/// `reef init` in `repo`, registered before: it writes its files and says
/// nothing of git.
async fn init_on_a_registered_repository(repo: &Fixture, daemon: &TestDaemon) {
    let output = reef_at(repo, daemon, &["init"]).await;

    assert_eq!(
        actions(&json(&output), &repo.root),
        pairs(&[("AGENTS.md", "wrote")])
    );
    assert_eq!(stderr(&output), "reef: files written, not committed\n");
    assert!(repo.read("AGENTS.md").contains("reef ws run"));
}

// Only `reef repo register` takes in git for a repository registered before:
// `reef init` may be one of several first commands, and another registers.
#[tokio::test(flavor = "multi_thread")]
async fn init_on_a_registered_repository_hides_no_commit() {
    let daemon = TestDaemon::start().await;
    let repo = Fixture::new();
    let root = &repo.root;
    let main = repo.read(".git/refs/heads/main").trim().to_owned();
    let empty = reef_testing::git::raw_tree(root, &[]);
    reef_testing::git::commit_tree(root, "refs/heads/gone", &empty, Some(&main));
    jj_git_init(root).await;
    json(&reef_at(&repo, &daemon, &["repo", "register"]).await);
    fs::remove_file(root.join(".git/refs/heads/gone")).unwrap();
    let op = || {
        with_jj(root, async |root| {
            let repo = Repo::open(root, &test_settings()).await.unwrap();
            repo.op_id()
        })
    };
    let before = op().await;

    init_on_a_registered_repository(&repo, &daemon).await;

    assert_eq!(op().await, before);
    let output = reef_at(&repo, &daemon, &["repo", "register"]).await;
    assert_eq!(json(&output)["abandoned_commits"], 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn init_on_a_registered_repository_passes_over_a_branch_git_cannot_read() {
    let daemon = TestDaemon::start().await;
    let repo = Fixture::new();
    json(&reef_at(&repo, &daemon, &["repo", "register"]).await);
    repo.write(".git/refs/heads/broken", "");

    init_on_a_registered_repository(&repo, &daemon).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn init_on_a_registered_repository_does_not_wait_for_jj() {
    let daemon = TestDaemon::start().await;
    let repo = Fixture::new();
    json(&reef_at(&repo, &daemon, &["repo", "register"]).await);
    let lock = fs::File::create(repo.root.join(".jj/repo/git_import_export.lock")).unwrap();
    lock.try_lock().unwrap();

    init_on_a_registered_repository(&repo, &daemon).await;
}

/// Four `reef log` that all find `repo` unregistered, so all four register it
/// (#812).
async fn four_first_logs(repo: &Fixture, daemon: &TestDaemon) -> Vec<Output> {
    let hold = hold_registrations(RegisterHold::Arriving).await;
    let logs: Vec<_> = (0..4)
        .map(|_| {
            let mut command = repo.reef(daemon.state_dir());
            command.arg("log");
            tokio::task::spawn_blocking(move || command.output().unwrap())
        })
        .collect();
    tokio::time::timeout(
        Duration::from_secs(60),
        registrations_reached(RegisterHold::Arriving, 4),
    )
    .await
    .expect("four registrations");
    drop(hold);
    let mut outputs = Vec::new();
    for log in logs {
        outputs.push(log.await.unwrap());
    }
    outputs
}

fn all_succeed(outputs: &[Output]) {
    for output in outputs {
        assert!(
            output.status.success(),
            "{:?}\n{}{}",
            output.status.code(),
            stdout(output),
            stderr(output)
        );
    }
}

// Commands that register a repository by themselves take nothing in from git:
// several that start together change nothing jj shows.
#[tokio::test(flavor = "multi_thread")]
async fn first_commands_together_hide_no_commit() {
    let daemon = TestDaemon::start().await;
    let repo = Fixture::new();
    let root = &repo.root;
    let main = repo.read(".git/refs/heads/main").trim().to_owned();
    let empty = reef_testing::git::raw_tree(root, &[]);
    reef_testing::git::commit_tree(root, "refs/heads/gone", &empty, Some(&main));
    jj_git_init(root).await;
    fs::remove_file(root.join(".git/refs/heads/gone")).unwrap();
    let op = || {
        with_jj(root, async |root| {
            let repo = Repo::open(root, &test_settings()).await.unwrap();
            repo.op_id()
        })
    };
    let before = op().await;

    all_succeed(&four_first_logs(&repo, &daemon).await);

    assert_eq!(op().await, before);
}

#[tokio::test(flavor = "multi_thread")]
async fn first_commands_together_pass_over_a_branch_git_cannot_read() {
    let daemon = TestDaemon::start().await;
    let repo = Fixture::new();
    repo.write(".git/refs/heads/broken", "");

    all_succeed(&four_first_logs(&repo, &daemon).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn first_commands_together_do_not_wait_for_jj() {
    let daemon = TestDaemon::start().await;
    let repo = Fixture::new();
    jj_git_init(&repo.root).await;
    let lock = fs::File::create(repo.root.join(".jj/repo/git_import_export.lock")).unwrap();
    lock.try_lock().unwrap();

    all_succeed(&four_first_logs(&repo, &daemon).await);
}

// A command never finds a repository that is registered and not open (#812).
#[tokio::test(flavor = "multi_thread")]
async fn a_command_during_a_first_registration_works() {
    let daemon = TestDaemon::start().await;
    let repo = Fixture::new();
    let hold = hold_registrations(RegisterHold::BeforeRow).await;
    let spawn = |args: &'static [&str]| {
        let mut command = repo.reef(daemon.state_dir());
        command.args(args);
        tokio::task::spawn_blocking(move || command.output().unwrap())
    };
    let first = spawn(&["repo", "register"]);
    registrations_reached(RegisterHold::BeforeRow, 1).await;
    registrations_reached(RegisterHold::Arriving, 1).await;

    let mut create = spawn(&["ws", "create"]);
    // It ends early, or it finds nothing registered and registers too.
    let early = tokio::select! {
        output = &mut create => Some(output.unwrap()),
        () = registrations_reached(RegisterHold::Arriving, 1) => None,
    };
    drop(hold);
    let created = match early {
        Some(output) => output,
        None => create.await.unwrap(),
    };

    all_succeed(&[first.await.unwrap(), created]);
}

/// #192: `--local` checks for its git working tree before it registers the
/// repository, so a repository git refuses is neither registered nor given
/// a `.jj`.
#[tokio::test(flavor = "multi_thread")]
async fn local_checks_git_before_registering() {
    let daemon = TestDaemon::start().await;
    let repo = Fixture::new();
    let mut command = repo.reef(daemon.state_dir());
    command
        .env("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["init", "--local"]);
    let output = tokio::task::spawn_blocking(move || command.output().unwrap())
        .await
        .unwrap();
    output.clone().assert().code(2);
    assert!(
        stdout(&output).contains("dubious ownership"),
        "{}",
        stdout(&output)
    );
    assert!(!repo.root.join(".jj").exists());

    let mut command = repo.reef(daemon.state_dir());
    command.args(["repo", "list"]);
    let listed = tokio::task::spawn_blocking(move || command.output().unwrap())
        .await
        .unwrap();
    assert_eq!(json(&listed), serde_json::json!([]));
}

#[test]
fn detects_claude_and_cursor() {
    let repo = Fixture::new();
    fs::create_dir(repo.root.join(".claude")).unwrap();
    fs::create_dir(repo.root.join(".cursor")).unwrap();
    let value = json(&repo.init(&[]));
    assert_eq!(value["registered"], Value::Null);
    assert_eq!(
        actions(&value, &repo.root),
        pairs(&[
            ("AGENTS.md", "wrote"),
            ("CLAUDE.md", "wrote"),
            (".claude/skills/reef/SKILL.md", "wrote"),
            (".mcp.json", "wrote"),
            (".cursor/rules/reef.mdc", "wrote"),
        ])
    );
    assert_eq!(
        section(&repo.read("CLAUDE.md")),
        section(&repo.read("AGENTS.md"))
    );
    let skill = repo.read(".claude/skills/reef/SKILL.md");
    assert!(
        skill.starts_with("---\nname: reef\ndescription: "),
        "{skill}"
    );
    assert!(skill.contains("## Commands"), "{skill}");
    let rule = repo.read(".cursor/rules/reef.mdc");
    assert!(rule.contains("\nalwaysApply: false\n"), "{rule}");
    assert!(rule.contains("## Commands"), "{rule}");

    // Named instead of detected: only what is named, and AGENTS.md.
    let other = Fixture::new();
    let value = json(&other.init(&["--agents", "cursor"]));
    assert_eq!(
        actions(&value, &other.root),
        pairs(&[("AGENTS.md", "wrote"), (".cursor/rules/reef.mdc", "wrote")])
    );
    let output = other.init(&["--agents", "auto,claude"]);
    output.clone().assert().code(2);
    assert!(
        stderr(&output).contains("--agents auto"),
        "{}",
        stderr(&output)
    );
    let value = json(&other.init(&["--agents", "none"]));
    assert_eq!(actions(&value, &other.root), pairs(&[]));
    let value = json(&other.init(&["--agents", "all"]));
    assert_eq!(
        actions(&value, &other.root),
        pairs(&[
            ("AGENTS.md", "unchanged"),
            ("CLAUDE.md", "wrote"),
            (".claude/skills/reef/SKILL.md", "wrote"),
            (".mcp.json", "wrote"),
            (".cursor/rules/reef.mdc", "unchanged"),
            (".agents/skills/reef/SKILL.md", "wrote"),
            (".codex/config.toml", "wrote"),
            ("opencode.json", "wrote"),
        ])
    );
}

/// With Reef's Claude Code plugin installed for this user or this
/// repository, `reef init` still writes `.mcp.json` but says the plugin
/// already serves its server; not when it skips the file, and not for an
/// install in another repository (#153).
#[test]
fn notes_the_plugins_server_beside_mcp_json() {
    const NOTE: &str = "Claude Code's reef plugin already serves Reef's MCP server";
    let repo = Fixture::new();
    fs::create_dir(repo.root.join(".claude")).unwrap();
    let noted = |output: &Output| stderr(output).contains(NOTE);
    let output = repo.init(&[]);
    assert!(!noted(&output), "{}", stderr(&output));

    let plugins = repo.home().join(".claude/plugins");
    fs::create_dir_all(&plugins).unwrap();
    let installed = |entries: &str| {
        fs::write(
            plugins.join("installed_plugins.json"),
            format!(r#"{{"version": 2, "plugins": {entries}}}"#),
        )
        .unwrap();
    };
    installed(r#"{"other@elsewhere": [{"scope": "user"}]}"#);
    let output = repo.init(&[]);
    assert!(!noted(&output), "{}", stderr(&output));
    installed(r#"{"reef@reef": [{"scope": "project", "projectPath": "/elsewhere"}]}"#);
    let output = repo.init(&[]);
    assert!(!noted(&output), "{}", stderr(&output));
    installed(&format!(
        r#"{{"reef@reef": [{{"scope": "local", "projectPath": {}}}]}}"#,
        serde_json::to_string(&repo.root).unwrap()
    ));
    let output = repo.init(&[]);
    assert!(noted(&output), "{}", stderr(&output));

    installed(r#"{"reef@reef": [{"scope": "user"}]}"#);
    let output = repo.init(&[]);
    let value = json(&output);
    assert!(
        actions(&value, &repo.root).contains(&(".mcp.json".to_owned(), "unchanged".to_owned())),
        "{value}"
    );
    assert!(noted(&output), "{}", stderr(&output));
    // No `.mcp.json` written, no note.
    let output = repo.init(&["--agents", "cursor"]);
    assert!(!noted(&output), "{}", stderr(&output));
    // A `.mcp.json` skipped as damaged has no `reef` server to decline.
    repo.write(".mcp.json", "[]\n");
    let output = repo.init(&[]);
    assert!(
        actions(&json(&output), &repo.root)
            .contains(&(".mcp.json".to_owned(), "skipped".to_owned())),
        "{}",
        stdout(&output)
    );
    assert!(!noted(&output), "{}", stderr(&output));
    fs::remove_file(repo.root.join(".mcp.json")).unwrap();

    // Claude Code's user directory moved by `CLAUDE_CONFIG_DIR`.
    let moved = repo.tmp.path().join("claude-config");
    fs::create_dir_all(moved.join("plugins")).unwrap();
    fs::rename(
        plugins.join("installed_plugins.json"),
        moved.join("plugins/installed_plugins.json"),
    )
    .unwrap();
    let state = repo.tmp.path().join("no-daemon");
    let run = |config: Option<&Path>| {
        let mut command = repo.reef(&state);
        if let Some(config) = config {
            command.env("CLAUDE_CONFIG_DIR", config);
        }
        command.args(["--no-register", "init"]).output().unwrap()
    };
    let output = run(None);
    assert!(!noted(&output), "{}", stderr(&output));
    let output = run(Some(&moved));
    assert!(noted(&output), "{}", stderr(&output));
}

#[test]
fn damaged_markers_and_newer_sections_are_skipped() {
    let repo = Fixture::new();
    let damaged = "<!-- reef:begin v1 -->\nno end\n";
    repo.write("AGENTS.md", damaged);
    let output = repo.init(&["-o", "text"]);
    output.clone().assert().success();
    assert!(
        stdout(&output).contains("skipped AGENTS.md (markers damaged)\n"),
        "{}",
        stdout(&output)
    );
    assert_eq!(repo.read("AGENTS.md"), damaged);
    let newer = "<!-- reef:begin v9 -->\nnewer\n<!-- reef:end -->\n";
    repo.write("AGENTS.md", newer);
    let value = json(&repo.init(&[]));
    assert_eq!(
        value["files"][0]["reason"],
        "section v9 is from a newer reef"
    );
    assert_eq!(repo.read("AGENTS.md"), newer);
}

/// An agent Reef recognizes running `reef init` (Claude Code, by
/// `CLAUDECODE=1`): `auto` writes its files though the repository has none
/// of them yet, a named list stays as named, and `--check` goes by the
/// files alone.
#[test]
fn a_running_agent_gets_its_files() {
    let repo = Fixture::new();
    let state = repo.tmp.path().join("no-daemon");
    let init = |args: &[&str]| {
        repo.reef(&state)
            .env("CLAUDECODE", "1")
            .args(["--no-register", "init"])
            .args(args)
            .output()
            .unwrap()
    };
    let value = json(&init(&[]));
    assert_eq!(
        actions(&value, &repo.root),
        pairs(&[
            ("AGENTS.md", "wrote"),
            ("CLAUDE.md", "wrote"),
            (".claude/skills/reef/SKILL.md", "wrote"),
            (".mcp.json", "wrote"),
        ])
    );
    init(&["--check"]).assert().code(0);
    // Outside Claude Code, the files it left are detected as before.
    json(&repo.init(&["--check"]));

    let other = Fixture::new();
    let value = json(
        &other
            .reef(&state)
            .env("CLAUDECODE", "1")
            .args(["--no-register", "init", "--agents", "cursor"])
            .output()
            .unwrap(),
    );
    assert_eq!(
        actions(&value, &other.root),
        pairs(&[("AGENTS.md", "wrote"), (".cursor/rules/reef.mdc", "wrote")])
    );
    // `--check` in Claude Code does not ask for files it never wrote.
    let plain = Fixture::new();
    json(&plain.init(&[]));
    plain
        .reef(&state)
        .env("CLAUDECODE", "1")
        .args(["--no-register", "init", "--check"])
        .output()
        .unwrap()
        .assert()
        .code(0);
}

/// `--check` registers nothing, so it needs no daemon even without
/// `--no-register`.
#[test]
fn check_runs_without_a_daemon() {
    let repo = Fixture::new();
    let state = repo.tmp.path().join("no-daemon");
    let output = repo
        .reef(&state)
        .args(["init", "--check"])
        .output()
        .unwrap();
    output.clone().assert().code(3);
    let value: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(value["error"]["next"], serde_json::json!(["reef", "init"]));
    assert!(!repo.root.join(".jj").exists());
}

#[test]
fn appends_to_existing_agents_md_without_touching_the_rest() {
    let repo = Fixture::new();
    let mine = "# Our agents\n\nRun `just ci` before you push.\n";
    repo.write("AGENTS.md", mine);
    let value = json(&repo.init(&[]));
    assert_eq!(
        actions(&value, &repo.root),
        pairs(&[("AGENTS.md", "updated")])
    );
    let text = repo.read("AGENTS.md");
    let at = text.find("<!-- reef:begin").unwrap();
    assert_eq!(&text[..at], format!("{mine}\n"));
    assert_eq!(&text[at + section(&text).len()..], "\n");

    // Edits around the section survive the next run byte for byte.
    let edited = format!("{text}\n## Later\n\nmore of ours\n");
    repo.write("AGENTS.md", &edited);
    let value = json(&repo.init(&[]));
    assert_eq!(
        actions(&value, &repo.root),
        pairs(&[("AGENTS.md", "unchanged")])
    );
    assert_eq!(repo.read("AGENTS.md"), edited);
}

#[test]
fn replaces_a_stale_section() {
    let repo = Fixture::new();
    let stale =
        "before\n<!-- reef:begin v1 -->\nWritten by an old reef.\n<!-- reef:end -->\nafter\n";
    repo.write("AGENTS.md", stale);
    let value = json(&repo.init(&[]));
    assert_eq!(
        actions(&value, &repo.root),
        pairs(&[("AGENTS.md", "updated")])
    );
    let text = repo.read("AGENTS.md");
    assert!(
        text.starts_with("before\n<!-- reef:begin v1 -->\n"),
        "{text}"
    );
    assert!(text.ends_with("<!-- reef:end -->\nafter\n"), "{text}");
    assert!(!text.contains("old reef"), "{text}");
    let value = json(&repo.init(&[]));
    assert_eq!(
        actions(&value, &repo.root),
        pairs(&[("AGENTS.md", "unchanged")])
    );
}

#[test]
fn claude_md_importing_agents_md_is_skipped() {
    let repo = Fixture::new();
    repo.write("CLAUDE.md", "@AGENTS.md\n");
    let value = json(&repo.init(&[]));
    assert_eq!(
        actions(&value, &repo.root),
        pairs(&[
            ("AGENTS.md", "wrote"),
            ("CLAUDE.md", "skipped"),
            (".claude/skills/reef/SKILL.md", "wrote"),
            (".mcp.json", "wrote"),
        ])
    );
    assert_eq!(value["files"][1]["reason"], "imports AGENTS.md");
    assert_eq!(repo.read("CLAUDE.md"), "@AGENTS.md\n");
    let output = repo.init(&["-o", "text"]);
    assert!(
        stdout(&output).contains("skipped CLAUDE.md (imports AGENTS.md)\n"),
        "{}",
        stdout(&output)
    );
}

#[test]
fn foreign_skill_file_is_not_overwritten() {
    let repo = Fixture::new();
    let foreign = "---\nname: reef\ndescription: ours\n---\n\nOur own notes.\n";
    repo.write(".claude/skills/reef/SKILL.md", foreign);
    let value = json(&repo.init(&[]));
    let skill = &value["files"][2];
    assert_eq!(skill["action"], "skipped", "{value}");
    assert_eq!(skill["reason"], "not written by reef init");
    assert_eq!(repo.read(".claude/skills/reef/SKILL.md"), foreign);
    // A skipped file is not stale: there is nothing init would write.
    repo.init(&["--check"]).assert().success();
}

#[test]
fn check_exit_codes() {
    let repo = Fixture::new();
    fs::create_dir(repo.root.join(".claude")).unwrap();
    let output = repo.init(&["--check"]);
    output.clone().assert().code(3);
    let value: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(value["error"]["kind"], "not_found");
    let message = value["error"]["message"].as_str().unwrap();
    assert!(message.contains("AGENTS.md (missing)"), "{message}");
    assert!(message.contains("SKILL.md (missing)"), "{message}");
    assert_eq!(
        value["error"]["next"],
        serde_json::json!(["reef", "init", "--no-register"])
    );
    assert_eq!(files(&repo.root), ["README"], "--check wrote something");

    json(&repo.init(&[]));
    let value = json(&repo.init(&["--check"]));
    assert!(
        actions(&value, &repo.root)
            .iter()
            .all(|(_, action)| action == "unchanged"),
        "{value}"
    );

    repo.write("CLAUDE.md", "mine\n");
    let output = repo.init(&["--check", "--agents", "claude"]);
    output.clone().assert().code(3);
    let value: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert!(
        value["error"]["message"]
            .as_str()
            .unwrap()
            .contains("CLAUDE.md (stale)"),
        "{value}"
    );
    assert_eq!(
        value["error"]["next"],
        serde_json::json!(["reef", "init", "--no-register", "--agents", "claude"])
    );
}

/// R2.13 test 17: Reef's entry in `.mcp.json`, and nothing else in it.
#[test]
fn mcp_json_entry() {
    let repo = Fixture::new();
    let value = json(&repo.init(&["--agents", "claude"]));
    assert!(
        actions(&value, &repo.root).contains(&(".mcp.json".to_owned(), "wrote".to_owned())),
        "{value}"
    );
    let written: Value = serde_json::from_str(&repo.read(".mcp.json")).unwrap();
    assert_eq!(
        written,
        serde_json::json!({"mcpServers": {"reef": {"type": "stdio", "command": "reef", "args": ["mcp"]}}})
    );
    let again = json(&repo.init(&["--agents", "claude"]));
    assert!(
        actions(&again, &repo.root).contains(&(".mcp.json".to_owned(), "unchanged".to_owned())),
        "{again}"
    );
    json(&repo.init(&["--check", "--agents", "claude"]));

    // Another server and a top-level key keep their order; Reef's comes
    // after the other server, and CRLF stays.
    let theirs = "{\r\n  \"mcpServers\": {\r\n    \"other\": {\"command\": \"x\"}\r\n  },\r\n  \"extra\": true\r\n}\r\n";
    repo.write(".mcp.json", theirs);
    json(&repo.init(&["--agents", "mcp"]));
    let merged = repo.read(".mcp.json");
    assert!(merged.contains("\r\n"), "{merged:?}");
    let at = |key: &str| {
        merged
            .find(key)
            .unwrap_or_else(|| panic!("{key}: {merged}"))
    };
    assert!(
        at("\"other\"") < at("\"reef\"") && at("\"reef\"") < at("\"extra\""),
        "{merged}"
    );
    // Issue #190: only Reef's lines are added, at the file's layout.
    assert_eq!(
        merged,
        "{\r\n  \"mcpServers\": {\r\n    \"other\": {\"command\": \"x\"},\r\n    \"reef\": {\r\n      \"type\": \"stdio\",\r\n      \"command\": \"reef\",\r\n      \"args\": [\r\n        \"mcp\"\r\n      ]\r\n    }\r\n  },\r\n  \"extra\": true\r\n}\r\n"
    );

    // Issue #190's file: tabs, inline arrays and `1e5` are kept, and the
    // file is not written again.
    let theirs = "{\n\t\"mcpServers\": {\n\t\t\"other\": {\"command\": \"npx\", \"args\": [\"-y\", \"x\"]},\n\t\t\"second\": {\"command\": \"y\"}\n\t},\n\t\"n\": 1e5\n}\n";
    let expected = "{\n\t\"mcpServers\": {\n\t\t\"other\": {\"command\": \"npx\", \"args\": [\"-y\", \"x\"]},\n\t\t\"second\": {\"command\": \"y\"},\n\t\t\"reef\": {\n\t\t\t\"type\": \"stdio\",\n\t\t\t\"command\": \"reef\",\n\t\t\t\"args\": [\n\t\t\t\t\"mcp\"\n\t\t\t]\n\t\t}\n\t},\n\t\"n\": 1e5\n}\n";
    repo.write(".mcp.json", theirs);
    let value = json(&repo.init(&["--agents", "mcp"]));
    assert!(
        actions(&value, &repo.root).contains(&(".mcp.json".to_owned(), "updated".to_owned())),
        "{value}"
    );
    assert_eq!(repo.read(".mcp.json"), expected);
    let again = json(&repo.init(&["--agents", "mcp"]));
    assert!(
        actions(&again, &repo.root).contains(&(".mcp.json".to_owned(), "unchanged".to_owned())),
        "{again}"
    );
    assert_eq!(repo.read(".mcp.json"), expected);
    json(&repo.init(&["--check", "--agents", "mcp"]));

    // An entry someone changed is kept, and is not stale.
    let changed = r#"{"mcpServers": {"reef": {"command": "reef", "args": ["mcp"], "env": {"REEF_AGENT": "me"}}}}"#;
    repo.write(".mcp.json", changed);
    let value = json(&repo.init(&["--agents", "mcp"]));
    let file = value["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|file| file["path"].as_str().unwrap().ends_with(".mcp.json"))
        .unwrap();
    assert_eq!(file["action"], "skipped", "{value}");
    assert_eq!(file["reason"], "mcpServers.reef is not reef init's");
    assert_eq!(repo.read(".mcp.json"), changed);
    json(&repo.init(&["--check", "--agents", "mcp"]));
    repo.write(".mcp.json", "not json");
    let value = json(&repo.init(&["--agents", "mcp"]));
    assert!(value.to_string().contains("not a JSON object"), "{value}");
    // `--agents mcp` writes AGENTS.md and .mcp.json only.
    let fresh = Fixture::new();
    let value = json(&fresh.init(&["--agents", "mcp"]));
    assert_eq!(
        actions(&value, &fresh.root),
        pairs(&[("AGENTS.md", "wrote"), (".mcp.json", "wrote")])
    );
    fs::remove_file(fresh.root.join(".mcp.json")).unwrap();
    let output = fresh.init(&["--check", "--agents", "mcp"]);
    output.clone().assert().code(3);
    assert!(
        stdout(&output).contains(".mcp.json (missing)"),
        "{}",
        stdout(&output)
    );
}

/// Issue #190: JSON with comments is never written; the reason says what
/// to add, or that Reef's entry is there.
#[test]
fn mcp_json_with_comments_is_skipped() {
    let repo = Fixture::new();
    // JSON with comments is not rewritten either; the reason says what to add.
    let jsonc = "{\n  // mine\n  \"mcpServers\": {}\n}\n";
    repo.write(".mcp.json", jsonc);
    let value = json(&repo.init(&["--agents", "mcp"]));
    assert!(
        value
            .to_string()
            .contains("comments and trailing commas are not rewritten; add {"),
        "{value}"
    );
    assert_eq!(repo.read(".mcp.json"), jsonc);
    json(&repo.init(&["--check", "--agents", "mcp"]));
    // With Reef's entry it is still skipped, not unchanged: whether Claude
    // Code reads such a file is not known.
    let jsonc = "{\n  // mine\n  \"mcpServers\": {\"reef\": {\"type\": \"stdio\", \"command\": \"reef\", \"args\": [\"mcp\"]}}\n}\n";
    repo.write(".mcp.json", jsonc);
    let value = json(&repo.init(&["--agents", "mcp"]));
    assert!(
        value
            .to_string()
            .contains("has Reef's entry, but comments and trailing commas are not standard JSON; check that Claude Code reads this file"),
        "{value}"
    );
    assert_eq!(repo.read(".mcp.json"), jsonc);
    json(&repo.init(&["--check", "--agents", "mcp"]));
}

#[test]
fn print_matches_section() {
    let repo = Fixture::new();
    let printed = repo.init(&["--print"]);
    printed.clone().assert().success();
    // Text even on a pipe, and nothing written.
    let printed = stdout(&printed);
    assert!(printed.starts_with("<!-- reef:begin v1 -->\n"), "{printed}");
    assert_eq!(files(&repo.root), ["README"]);
    json(&repo.init(&[]));
    assert_eq!(repo.read("AGENTS.md"), printed);
    let value = json(&repo.init(&["--print", "-o", "json"]));
    assert_eq!(format!("{}\n", value["section"].as_str().unwrap()), printed);
}

#[test]
fn user_skill() {
    let repo = Fixture::new();
    // No agent has run on this machine: nothing outside the repository.
    let value = json(&repo.init(&["--user"]));
    assert_eq!(
        actions(&value, &repo.root),
        pairs(&[("AGENTS.md", "wrote")])
    );
    // Claude Code has (`~/.claude`): its skill, and its files here.
    fs::create_dir(repo.home().join(".claude")).unwrap();
    let value = json(&repo.init(&["--user"]));
    let user = repo.home().join(".claude/skills/reef/SKILL.md");
    assert_eq!(
        actions(&value, &repo.root),
        pairs(&[
            ("AGENTS.md", "unchanged"),
            ("CLAUDE.md", "wrote"),
            (".claude/skills/reef/SKILL.md", "wrote"),
            (".mcp.json", "wrote"),
            (user.to_str().unwrap(), "wrote"),
        ])
    );
    assert_eq!(
        fs::read_to_string(&user).unwrap(),
        repo.read(".claude/skills/reef/SKILL.md")
    );

    let output = repo
        .reef(&repo.tmp.path().join("no-daemon"))
        .env_remove("HOME")
        .args(["--no-register", "init", "--user"])
        .output()
        .unwrap();
    output.clone().assert().code(2);
    assert!(
        stderr(&output).contains("HOME is not set"),
        "{}",
        stderr(&output)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn init_is_non_interactive() {
    let daemon = TestDaemon::start().await;
    let repo = Fixture::new();
    repo.write("AGENTS.md", "mine\n");
    repo.write(".claude/skills/reef/SKILL.md", "not ours\n");
    for args in [&["init"][..], &["init", "--check"], &["init", "--print"]] {
        let mut command = repo.reef(daemon.state_dir());
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let status = tokio::task::spawn_blocking(move || {
            let mut child = command.spawn().unwrap();
            let started = Instant::now();
            loop {
                if let Some(status) = child.try_wait().unwrap() {
                    return status;
                }
                // A command waiting on stdin never finishes.
                if started.elapsed() > Duration::from_secs(60) {
                    let _ = child.kill();
                    panic!("reef {args:?} did not finish with stdin closed");
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        })
        .await
        .unwrap();
        assert!(status.success(), "{args:?}: {status}");
    }
}

// R2.25 11: Codex and opencode, detected by their files, get the shared
// skill and their MCP entries; `--user` with an agent named writes its
// home files though no home directory shows it.
#[test]
fn init_writes_the_new_agents() {
    let repo = Fixture::new();
    fs::create_dir(repo.root.join(".codex")).unwrap();
    repo.write("opencode.json", "{\"model\": \"x\"}\n");
    let value = json(&repo.init(&[]));
    assert_eq!(
        actions(&value, &repo.root),
        pairs(&[
            ("AGENTS.md", "wrote"),
            (".agents/skills/reef/SKILL.md", "wrote"),
            (".codex/config.toml", "wrote"),
            ("opencode.json", "updated"),
        ])
    );
    let skill = repo.read(".agents/skills/reef/SKILL.md");
    assert!(
        skill.contains("\nmetadata:\n  generated-by: reef init\n"),
        "{skill}"
    );
    assert!(
        repo.read(".codex/config.toml")
            .contains("[mcp_servers.reef]")
    );
    let opencode: Value = serde_json::from_str(&repo.read("opencode.json")).unwrap();
    assert_eq!(opencode["model"], "x");
    assert_eq!(
        opencode["mcp"]["reef"]["command"],
        serde_json::json!(["reef", "mcp"])
    );
    let again = json(&repo.init(&[]));
    assert!(
        actions(&again, &repo.root)
            .iter()
            .all(|(_, action)| action == "unchanged"),
        "{again}"
    );
    repo.init(&["--check"]).assert().success();
    repo.write(
        ".agents/skills/reef/SKILL.md",
        "---\ngenerated-by: reef init\n---\nold\n",
    );
    let stale = repo.init(&["--check"]);
    stale.clone().assert().code(3);
    assert!(
        stdout(&stale).contains(".agents/skills/reef/SKILL.md (stale)"),
        "{}",
        stdout(&stale)
    );

    // Named with --user: written in the home directory with nothing there.
    let other = Fixture::new();
    let value = json(&other.init(&["--agents", "codex,opencode", "--user"]));
    let home = other.home();
    let written: Vec<String> = actions(&value, &other.root)
        .into_iter()
        .map(|(path, _)| path)
        .collect();
    for path in [
        home.join(".agents/skills/reef/SKILL.md"),
        home.join(".codex/config.toml"),
        home.join(".config/opencode/opencode.json"),
    ] {
        assert!(
            written.contains(&path.display().to_string()),
            "{path:?} in {written:?}"
        );
        assert!(path.exists(), "{path:?}");
    }
    assert_eq!(
        written
            .iter()
            .filter(|path| path.ends_with(".agents/skills/reef/SKILL.md"))
            .count(),
        2,
        "the shared skill is written once per place: {written:?}"
    );
}

/// Runs the `git` CLI in `repo`'s root and returns its stdout.
fn git(repo: &Fixture, args: &[&str]) -> String {
    let output = Command::new("git")
        .env("HOME", repo.home())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .current_dir(&repo.root)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {}", stderr(&output));
    stdout(&output)
}

/// A repository whose team committed its own agent files (#192).
fn team_repo() -> Fixture {
    let repo = Fixture::new();
    repo.write("AGENTS.md", "# Team\n\nOur rules.\n");
    repo.write(
        ".mcp.json",
        "{\n  \"mcpServers\": {\n    \"team\": {\n      \"command\": \"team-mcp\"\n    }\n  }\n}\n",
    );
    repo.write(".codex/config.toml", "model = \"team\"\n");
    repo.write("CLAUDE.md", "@AGENTS.md\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "team files"]);
    repo
}

const TEAM_FILES: [&str; 4] = ["AGENTS.md", ".mcp.json", ".codex/config.toml", "CLAUDE.md"];

/// The file `name` in `value`'s report.
fn reported<'a>(value: &'a Value, root: &Path, name: &str) -> &'a Value {
    value["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|file| Path::new(file["path"].as_str().unwrap()) == root.join(name))
        .unwrap_or_else(|| panic!("{name} in {value}"))
}

/// #192: `--local` on a team's repository writes only what git does not
/// show, and keeps it current.
#[test]
fn local_writes_only_files_git_does_not_show() {
    let repo = team_repo();
    let before: Vec<String> = TEAM_FILES.iter().map(|name| repo.read(name)).collect();
    let value = json(&repo.init(&["--local"]));
    let codex = repo.home().join(".codex/config.toml");
    assert_eq!(
        actions(&value, &repo.root),
        pairs(&[
            ("AGENTS.md", "skipped"),
            ("CLAUDE.local.md", "wrote"),
            (".claude/skills/reef/SKILL.md", "wrote"),
            (".mcp.json", "skipped"),
            (".agents/skills/reef/SKILL.md", "wrote"),
            (&codex.display().to_string(), "skipped"),
            // `gix::init`'s template has one already.
            (".git/info/exclude", "updated"),
        ])
    );
    for name in ["AGENTS.md", ".mcp.json"] {
        let file = reported(&value, &repo.root, name);
        assert!(
            file["reason"].as_str().is_some_and(|why| !why.is_empty()),
            "{file}"
        );
        assert_eq!(file["tracked"], true, "{file}");
    }
    let mcp = reported(&value, &repo.root, ".mcp.json")["reason"]
        .as_str()
        .unwrap();
    assert!(
        mcp.contains("claude mcp add --scope local reef -- reef mcp"),
        "{mcp}"
    );
    assert_eq!(git(&repo, &["status", "--porcelain"]), "");
    let after: Vec<String> = TEAM_FILES.iter().map(|name| repo.read(name)).collect();
    assert_eq!(before, after, "a tracked file changed");
    assert!(section(&repo.read("CLAUDE.local.md")).contains("reef ws run"));
    assert!(repo.root.join(".claude/skills/reef/SKILL.md").is_file());
    assert!(repo.root.join(".agents/skills/reef/SKILL.md").is_file());
    assert!(!repo.home().join(".codex").exists());
    let exclude = repo.read(".git/info/exclude");
    assert!(
        exclude.ends_with(
            "\n/CLAUDE.local.md\n/.claude/skills/reef/SKILL.md\n/.agents/skills/reef/SKILL.md\n"
        ),
        "{exclude}"
    );
    assert!(
        !value["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|file| file["path"].as_str().unwrap().ends_with("opencode.json")),
        "{value}"
    );
    assert!(
        value.get("hint").is_none() && value.get("next").is_none(),
        "{value}"
    );

    let again = json(&repo.init(&["--local"]));
    assert!(
        actions(&again, &repo.root)
            .iter()
            .all(|(_, action)| action == "unchanged" || action == "skipped"),
        "{again}"
    );
    repo.init(&["--check", "--local"]).assert().success();

    repo.write(
        ".git/info/exclude",
        "# mine\n/CLAUDE.local.md\n/.agents/skills/reef/SKILL.md",
    );
    let stale = repo.init(&["--check", "--local"]);
    stale.clone().assert().code(3);
    let error: Value = serde_json::from_str(&stdout(&stale)).unwrap();
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains(".git/info/exclude (stale)"),
        "{error}"
    );
    assert_eq!(
        error["error"]["next"],
        serde_json::json!(["reef", "init", "--no-register", "--local"])
    );
    let repaired = json(&repo.init(&["--local"]));
    assert_eq!(
        reported(&repaired, &repo.root, ".git/info/exclude")["action"],
        "updated"
    );
    assert_eq!(
        repo.read(".git/info/exclude"),
        "# mine\n/CLAUDE.local.md\n/.agents/skills/reef/SKILL.md\n/.claude/skills/reef/SKILL.md\n"
    );
    assert_eq!(git(&repo, &["status", "--porcelain"]), "");
}

/// #192: under `auto`, `--local` writes no user-level file for an agent
/// whose home directory is missing, though the repository has its files,
/// and names the `--agents` value that writes it.
#[test]
fn local_writes_no_user_file_for_an_agent_this_user_lacks() {
    let repo = team_repo();
    repo.write("opencode.json", "{}\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "opencode"]);
    fs::create_dir(repo.home().join(".claude")).unwrap();
    let codex_home = repo.home().join(".codex");
    let opencode_home = repo.home().join(".config/opencode");
    let value = json(&repo.init(&["--local"]));
    for (dir, file, agent) in [
        (&codex_home, "config.toml", "codex"),
        (&opencode_home, "opencode.json", "opencode"),
    ] {
        let path = dir.join(file);
        let file = reported(&value, &repo.root, path.to_str().unwrap());
        assert_eq!(file["action"], "skipped", "{value}");
        let reason = file["reason"].as_str().unwrap();
        assert!(
            reason.contains(&format!("{} not found", dir.display()))
                && reason.contains(&format!("reef init --local --agents {agent}")),
            "{reason}"
        );
        assert!(!dir.exists(), "{}", dir.display());
    }
    assert!(!repo.home().join(".config").exists());
    assert_eq!(git(&repo, &["status", "--porcelain"]), "");

    let value = json(&repo.init(&["--local", "--agents", "codex"]));
    let codex = codex_home.join("config.toml");
    assert_eq!(
        reported(&value, &repo.root, codex.to_str().unwrap())["action"],
        "wrote"
    );
    assert!(
        fs::read_to_string(&codex)
            .unwrap()
            .contains("[mcp_servers.reef]")
    );
    assert_eq!(git(&repo, &["status", "--porcelain"]), "");
}

/// #192: on a repository whose only agent file is a committed AGENTS.md,
/// `--local` writes for the agents whose home directories exist, and none
/// of the user-level skills `--user` would add.
#[test]
fn local_finds_the_agents_this_user_runs() {
    let repo = Fixture::new();
    repo.write("AGENTS.md", "# Team\n\nOur rules.\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "team files"]);
    fs::create_dir(repo.home().join(".claude")).unwrap();
    fs::create_dir(repo.home().join(".codex")).unwrap();
    let output = repo.init(&["--local"]);
    let value = json(&output);
    let codex = repo.home().join(".codex/config.toml");
    assert_eq!(
        actions(&value, &repo.root),
        pairs(&[
            ("AGENTS.md", "skipped"),
            ("CLAUDE.local.md", "wrote"),
            (".claude/skills/reef/SKILL.md", "wrote"),
            (".mcp.json", "skipped"),
            (".agents/skills/reef/SKILL.md", "wrote"),
            (&codex.display().to_string(), "wrote"),
            (".git/info/exclude", "updated"),
        ])
    );
    assert!(section(&repo.read("CLAUDE.local.md")).contains("reef ws run"));
    assert!(repo.root.join(".claude/skills/reef/SKILL.md").is_file());
    assert!(repo.root.join(".agents/skills/reef/SKILL.md").is_file());
    assert!(
        fs::read_to_string(&codex)
            .unwrap()
            .contains("[mcp_servers.reef]")
    );
    assert!(repo.read(".git/info/exclude").ends_with(
        "\n/CLAUDE.local.md\n/.claude/skills/reef/SKILL.md\n/.agents/skills/reef/SKILL.md\n"
    ));
    assert!(!repo.home().join(".claude/skills").exists());
    assert!(!repo.home().join(".agents").exists());
    assert_eq!(git(&repo, &["status", "--porcelain"]), "");
    assert!(
        stderr(&output).contains("reef: files written, and git shows none of them"),
        "{}",
        stderr(&output)
    );
}

/// #192: plain `reef init` says which files it changed that git tracks,
/// and how to set Reef up for this user alone.
#[test]
fn plain_init_names_tracked_files_and_local() {
    let repo = team_repo();
    let value = json(&repo.init(&[]));
    for (name, tracked) in [
        ("AGENTS.md", true),
        (".mcp.json", true),
        (".codex/config.toml", true),
        (".claude/skills/reef/SKILL.md", false),
    ] {
        assert_eq!(
            reported(&value, &repo.root, name)["tracked"],
            tracked,
            "{name}"
        );
    }
    assert_eq!(
        value["hint"],
        "git tracks AGENTS.md, .mcp.json, .codex/config.toml, so committing these edits sets \
         Reef up for everyone who works in this repository. To set it up for yourself only, \
         undo this run's edits to them. Then run reef init --local."
    );
    assert_eq!(
        value["next"],
        serde_json::json!(["reef", "init", "--no-register", "--local"])
    );

    git(&repo, &["checkout", "--", "."]);
    let output = repo.init(&["-o", "text"]);
    output.clone().assert().success();
    let text = stdout(&output);
    assert!(text.contains("\nhint: git tracks AGENTS.md"), "{text}");
    assert!(
        text.ends_with("\nnext: reef init --no-register --local\n"),
        "{text}"
    );

    let fresh = Fixture::new();
    fs::create_dir(fresh.root.join(".claude")).unwrap();
    fresh.write("AGENTS.md", "# Mine\n");
    let value = json(&fresh.init(&[]));
    assert_eq!(
        reported(&value, &fresh.root, "AGENTS.md")["action"],
        "updated"
    );
    assert!(
        value.get("hint").is_none() && value.get("next").is_none(),
        "{value}"
    );
}

/// #192: `--local` needs git's ignore list.
#[test]
fn local_outside_a_git_working_tree_is_a_usage_error() {
    let repo = Fixture::new();
    let plain = repo.tmp.path().join("plain");
    fs::create_dir(&plain).unwrap();
    let output = repo.init(&["--local", plain.to_str().unwrap()]);
    output.clone().assert().code(2);
    let error: Value = serde_json::from_str(&stdout(&output)).unwrap();
    let message = error["error"]["message"].as_str().unwrap();
    let prefix = format!(
        "--local lists Reef's files in git's info/exclude, and git found no working tree whose \
         top is {}: ",
        plain.canonicalize().unwrap().display()
    );
    assert!(
        message.starts_with(&prefix) && message.contains("not a git repository"),
        "{message}"
    );
    assert_eq!(files(&plain), Vec::<String>::new());
}

/// #192: when git refuses the repository, as it does one owned by another
/// user, `--local` and plain init say what git said.
#[test]
fn init_says_why_git_refused_the_repository() {
    let repo = team_repo();
    let init = |args: &[&str]| {
        repo.reef(&repo.tmp.path().join("no-daemon"))
            .env("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["--no-register", "init"])
            .args(args)
            .output()
            .unwrap()
    };
    let local = init(&["--local"]);
    local.clone().assert().code(2);
    let error: Value = serde_json::from_str(&stdout(&local)).unwrap();
    let message = error["error"]["message"].as_str().unwrap();
    assert!(message.contains("dubious ownership"), "{message}");
    assert!(!repo.root.join("CLAUDE.local.md").exists());

    let plain = init(&[]);
    json(&plain);
    let text = stderr(&plain);
    assert!(
        text.contains("reef: could not ask git which files it tracks: ")
            && text.contains("dubious ownership"),
        "{text}"
    );
}

/// #192: the hint names every file plain init left in the repository, so
/// that following it leaves git showing nothing after `--local`.
#[test]
fn plain_init_hint_names_the_files_it_created() {
    let repo = Fixture::new();
    repo.write("CLAUDE.md", "# Team\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "team files"]);
    let value = json(&repo.init(&[]));
    assert_eq!(
        value["hint"],
        "git tracks CLAUDE.md, so committing these edits sets Reef up for everyone who works \
         in this repository. To set it up for yourself only, undo this run's edits to them. \
         Delete AGENTS.md, .mcp.json. Then run reef init --local."
    );
    git(&repo, &["checkout", "--", "CLAUDE.md"]);
    for name in ["AGENTS.md", ".mcp.json"] {
        fs::remove_file(repo.root.join(name)).unwrap();
    }
    json(&repo.init(&["--local"]));
    assert_eq!(git(&repo, &["status", "--porcelain"]), "");
    assert_eq!(repo.read("CLAUDE.md"), "# Team\n");
}

/// #192: `--local` writes nothing inside a nested repository or submodule,
/// whose changes the top repository's info/exclude cannot hide.
#[test]
fn local_skips_files_inside_a_nested_repository() {
    let repo = Fixture::new();
    repo.write(".claude/README", "ours\n");
    git(&repo, &["-C", ".claude", "init", "-q"]);
    git(&repo, &["-C", ".claude", "add", "-A"]);
    git(&repo, &["-C", ".claude", "commit", "-q", "-m", "nested"]);
    git(&repo, &["-c", "advice.addEmbeddedRepo=false", "add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "nested repository"]);
    let value = json(&repo.init(&["--local"]));
    let skill = reported(&value, &repo.root, ".claude/skills/reef/SKILL.md");
    assert_eq!(skill["action"], "skipped", "{value}");
    assert_eq!(skill["reason"], "inside another git repository", "{value}");
    assert!(!repo.root.join(".claude/skills").exists());
    assert!(section(&repo.read("CLAUDE.local.md")).contains("reef ws run"));
    assert!(!repo.read(".git/info/exclude").contains(".claude"));
    assert_eq!(git(&repo, &["status", "--porcelain"]), "");
}

/// #192: a submodule that is not initialized has no `.git` yet, and
/// `--local` still writes nothing in its directory.
#[test]
fn local_skips_files_inside_an_uninitialized_submodule() {
    let repo = Fixture::new();
    repo.write(
        ".gitmodules",
        "[submodule \"claude\"]\n\tpath = .claude\n\turl = ../claude\n",
    );
    fs::create_dir(repo.root.join(".claude")).unwrap();
    let head = git(&repo, &["rev-parse", "HEAD"]);
    let gitlink = format!("160000,{},.claude", head.trim());
    git(&repo, &["update-index", "--add", "--cacheinfo", &gitlink]);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "submodule"]);
    let value = json(&repo.init(&["--local"]));
    let skill = reported(&value, &repo.root, ".claude/skills/reef/SKILL.md");
    assert_eq!(skill["action"], "skipped", "{value}");
    assert_eq!(skill["reason"], "inside another git repository", "{value}");
    assert_eq!(files(&repo.root.join(".claude")), Vec::<String>::new());
    assert!(section(&repo.read("CLAUDE.local.md")).contains("reef ws run"));
    assert_eq!(git(&repo, &["status", "--porcelain"]), "");
}

/// #192: Reef names the repository by its root alone; `GIT_DIR` pointing
/// at another repository, or a pathspec variable, changes nothing.
#[test]
fn local_ignores_the_git_environment() {
    let repo = team_repo();
    let other = repo.tmp.path().join("other");
    fs::create_dir(&other).unwrap();
    reef_testing::git::init_repo(&other, &[("README", "other\n")]);
    let other_exclude = other.join(".git/info/exclude");
    let other_before = fs::read(&other_exclude).ok();
    let before: Vec<String> = TEAM_FILES.iter().map(|name| repo.read(name)).collect();
    let output = repo
        .reef(&repo.tmp.path().join("no-daemon"))
        .env("GIT_DIR", other.join(".git"))
        // Would stop git reading the `:(literal,icase)` pathspecs.
        .env("GIT_LITERAL_PATHSPECS", "1")
        .args(["--no-register", "init", "--local"])
        .output()
        .unwrap();
    let value = json(&output);
    for name in ["AGENTS.md", ".mcp.json"] {
        assert_eq!(
            reported(&value, &repo.root, name)["tracked"],
            true,
            "{value}"
        );
    }
    let after: Vec<String> = TEAM_FILES.iter().map(|name| repo.read(name)).collect();
    assert_eq!(before, after, "a tracked file changed");
    assert_eq!(fs::read(&other_exclude).ok(), other_before);
    assert!(repo.read(".git/info/exclude").contains("/CLAUDE.local.md"));
    assert_eq!(git(&repo, &["status", "--porcelain"]), "");
}

/// #192: plain init asks git only for the hint, so a git that cannot list
/// its files does not fail it, and it says so; `--local`, which needs the
/// answer, fails.
#[test]
fn a_damaged_index_fails_only_local() {
    let repo = team_repo();
    fs::write(repo.root.join(".git/index"), "not an index").unwrap();
    let local = repo.init(&["--local"]);
    assert!(!local.status.success(), "{}", stdout(&local));
    assert!(!repo.root.join("CLAUDE.local.md").exists());
    let plain = repo.init(&[]);
    let value = json(&plain);
    assert_eq!(
        reported(&value, &repo.root, "AGENTS.md")["action"],
        "updated"
    );
    assert_eq!(reported(&value, &repo.root, "AGENTS.md")["tracked"], false);
    assert!(value.get("hint").is_none(), "{value}");
    let text = stderr(&plain);
    assert!(
        text.contains("reef: could not ask git which files it tracks: git ls-files: "),
        "{text}"
    );
}

/// #192: a committed .gitignore rule that un-ignores a file outranks
/// info/exclude, so `--local` names the file git still shows, and the rule.
#[test]
fn local_names_a_file_a_gitignore_rule_still_shows() {
    let repo = team_repo();
    repo.write(".gitignore", "!*.local.md\n");
    git(&repo, &["add", ".gitignore"]);
    git(&repo, &["commit", "-q", "-m", "gitignore"]);
    let output = repo.init(&["--local"]);
    let value = json(&output);
    let hint = value["hint"].as_str().unwrap_or_else(|| panic!("{value}"));
    assert!(
        hint.contains("CLAUDE.local.md") && hint.contains(".gitignore:1: !*.local.md"),
        "{hint}"
    );
    assert!(!hint.contains(".claude/skills"), "{hint}");
    assert_eq!(
        git(&repo, &["status", "--porcelain"]),
        "?? CLAUDE.local.md\n"
    );
    let text = stderr(&output);
    assert!(!text.contains("git shows none"), "{text}");
    assert!(
        text.contains("reef: files written, not committed"),
        "{text}"
    );
}

/// #192: an info/exclude Reef cannot read as text fails `--local` before it
/// writes anything.
#[test]
fn local_fails_on_an_exclude_that_is_not_utf8() {
    let repo = team_repo();
    fs::write(repo.root.join(".git/info/exclude"), b"\xff\xfe\n").unwrap();
    let output = repo.init(&["--local"]);
    assert!(!output.status.success(), "{}", stdout(&output));
    let error: Value = serde_json::from_str(&stdout(&output)).unwrap();
    let message = error["error"]["message"].as_str().unwrap();
    assert!(message.contains("info/exclude"), "{error}");
    assert!(!repo.root.join("CLAUDE.local.md").exists());
    assert!(!repo.root.join(".claude/skills").exists());
    assert_eq!(git(&repo, &["status", "--porcelain"]), "");
}

/// #192: `--local` writes through a symbolic link at info/exclude.
#[test]
fn local_writes_through_a_linked_exclude() {
    let repo = team_repo();
    let exclude = repo.root.join(".git/info/exclude");
    let real = repo.tmp.path().join("exclude");
    fs::write(&real, "# mine\n").unwrap();
    fs::remove_file(&exclude).unwrap();
    std::os::unix::fs::symlink(&real, &exclude).unwrap();
    let value = json(&repo.init(&["--local"]));
    assert_eq!(
        reported(&value, &repo.root, ".git/info/exclude")["action"],
        "updated"
    );
    assert!(fs::symlink_metadata(&exclude).unwrap().is_symlink());
    assert!(
        fs::read_to_string(&real)
            .unwrap()
            .starts_with("# mine\n/CLAUDE.local.md\n")
    );
    assert_eq!(git(&repo, &["status", "--porcelain"]), "");
}
