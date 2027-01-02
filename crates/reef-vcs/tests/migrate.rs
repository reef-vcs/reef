//! `reef repo migrate --check` (R4.03 PR 9e-2) with the real binaries: it
//! says what stands in the way, its printed next steps run, and it leaves
//! the repository byte for byte as it was, however it ends.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]

mod common;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, kill};
use nix::sys::stat::Mode;
use nix::unistd::{Pid, mkfifo};
use reef_store_core::limits::{MAX_COMMIT_PARENTS, MAX_COMMIT_TREES};
use serde_json::Value;
use tempfile::TempDir;

const STAGING: &str = ".jj/repo.migrating";

/// A file of jj's that a check reads part way: after it has looked for a
/// cancel and made staging, and before it converts anything. A named pipe
/// here holds it there.
const CONVERTING: &str = ".jj/repo/submodule_store/held";

/// What a check is refused with while the daemon still has another.
const BUSY: &str = "maintenance in progress (a migration check)";

/// A daemon of its own, in a process, so it can be killed.
struct Env {
    tmp: TempDir,
    daemon: Option<Child>,
}

impl Env {
    fn start() -> Self {
        // Short, so the socket's path fits.
        let tmp = tempfile::Builder::new()
            .prefix("reef-")
            .tempdir_in("/tmp")
            .unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        std::fs::create_dir(dir.join("home")).unwrap();
        std::fs::create_dir(dir.join("bin")).unwrap();
        std::fs::write(dir.join("jj.toml"), "").unwrap();
        // The default floor is a twentieth of the volume, which a test
        // machine may not have free.
        std::fs::write(dir.join("config.toml"), "[disk]\nfloor = \"0\"\n").unwrap();
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_reef"), dir.join("bin/reef")).unwrap();
        common::daemon_beside(&dir.join("bin"));
        let mut env = Self { tmp, daemon: None };
        env.start_daemon();
        env
    }

    fn dir(&self) -> PathBuf {
        self.tmp.path().canonicalize().unwrap()
    }

    /// `command` with this environment and nothing of the user's.
    fn prepare(&self, mut command: Command) -> Command {
        let dir = self.dir();
        let path = std::env::var("PATH").unwrap_or_default();
        command
            .env_remove("RUST_LOG")
            .env_remove("REEF_LOG")
            .env_remove("REEF_OUTPUT")
            .env_remove("REEF_AGENT")
            // What says an agent runs this, which CI does not set.
            .env_remove("AI_AGENT")
            .env_remove("CLAUDECODE")
            .env_remove("OPENCODE")
            .env("HOME", dir.join("home"))
            .env("REEF_STATE_DIR", dir.join("state"))
            .env("REEF_SOCKET", dir.join("state/daemon.sock"))
            .env("REEF_CONFIG", dir.join("config.toml"))
            .env("PATH", format!("{}:{path}", dir.join("bin").display()))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Reef Test")
            .env("GIT_AUTHOR_EMAIL", "reef-test@example.com")
            .env("GIT_COMMITTER_NAME", "Reef Test")
            .env("GIT_COMMITTER_EMAIL", "reef-test@example.com")
            .env("JJ_CONFIG", dir.join("jj.toml"))
            .env("JJ_USER", "Reef Test")
            .env("JJ_EMAIL", "reef-test@example.com")
            .current_dir(&dir);
        command
    }

    fn start_daemon(&mut self) {
        let mut command = self.prepare(Command::new(common::daemon_bin()));
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = command.spawn().unwrap();
        self.daemon = Some(child);
        let socket = self.dir().join("state/daemon.sock");
        wait_for("the daemon to listen", || {
            UnixStream::connect(&socket).is_ok()
        });
    }

    fn daemon_pid(&self) -> Pid {
        Pid::from_raw(i32::try_from(self.daemon.as_ref().unwrap().id()).unwrap())
    }

    fn reef_command(&self, args: &[&str]) -> Command {
        let mut command = self.prepare(Command::new(env!("CARGO_BIN_EXE_reef")));
        command.arg("--no-autostart").args(args);
        command
    }

    fn reef(&self, args: &[&str]) -> Output {
        let output = self.reef_command(args).output().unwrap();
        common::schema::check(args, &output);
        output
    }

    /// The check's report on `root`. The daemon is free a moment after the
    /// repository of the check before is, so a refusal for that is asked again.
    fn check(&self, root: &Path) -> Value {
        let args = ["repo", "migrate", "--check", root.to_str().unwrap()];
        let mut output = None;
        wait_for("the daemon to be free", || {
            let answer = self.reef(&args);
            let busy = stderr(&answer).contains(BUSY);
            output = Some(answer);
            !busy
        });
        let output = output.unwrap();
        assert!(output.status.success(), "{}", stderr(&output));
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn git(&self, dir: &Path, args: &[&str]) -> String {
        let mut command = self.prepare(Command::new("git"));
        let output = command.current_dir(dir).args(args).output().unwrap();
        assert!(output.status.success(), "git {args:?}: {}", stderr(&output));
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    /// Runs a printed command as a person would paste it.
    fn paste(&self, command: &str) {
        let mut shell = self.prepare(Command::new("sh"));
        let output = shell.args(["-c", command]).output().unwrap();
        assert!(output.status.success(), "{command}: {}", stderr(&output));
    }

    /// Runs a printed command where there is no `jj`.
    #[track_caller]
    fn paste_without_jj(&self, command: &str) {
        let path = format!("{}:/usr/bin:/bin", self.dir().join("bin").display());
        let mut shell = self.prepare(Command::new("sh"));
        shell.env("PATH", &path);
        let found = shell.args(["-c", "command -v jj"]).output().unwrap();
        assert!(!found.status.success(), "jj is on {path}");
        let mut shell = self.prepare(Command::new("sh"));
        let output = shell
            .env("PATH", path)
            .args(["-c", command])
            .output()
            .unwrap();
        assert!(output.status.success(), "{command}: {}", stderr(&output));
    }

    /// Runs every `next` of the report, without `jj`, and checks again.
    #[track_caller]
    fn follow(&self, root: &Path, report: &Value) -> Value {
        let nexts: Vec<_> = report["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|blocker| blocker["next"].as_str())
            .collect();
        assert!(!nexts.is_empty(), "no next step: {report}");
        for next in nexts {
            self.paste_without_jj(next);
        }
        self.check(root)
    }

    fn register_output(&self, root: &Path) -> Output {
        self.reef(&["repo", "register", root.to_str().unwrap()])
    }

    /// A git repository at `root` that git does not repack behind a test's
    /// back, as it would a few thousand loose objects.
    fn init(&self, root: &Path) {
        std::fs::create_dir(root).unwrap();
        self.git(root, &["init", "-q", "-b", "main"]);
        self.git(root, &["config", "gc.auto", "0"]);
        self.git(root, &["config", "maintenance.auto", "false"]);
    }

    /// A registered repository named `name` with `files` files in its
    /// history.
    fn repository(&self, name: &str, files: usize) -> PathBuf {
        let root = self.dir().join(name);
        self.init(&root);
        std::fs::write(root.join("first"), "one\n").unwrap();
        self.git(&root, &["add", "-A"]);
        self.git(&root, &["commit", "-qm", "first"]);
        for n in 0..files {
            let dir = root.join(format!("d{}", n % 50));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(format!("f{n}")), format!("file {n}\n")).unwrap();
        }
        std::fs::write(root.join("second"), "two\n").unwrap();
        self.git(&root, &["add", "-A"]);
        self.git(&root, &["commit", "-qm", "second"]);
        self.register(&root);
        root
    }

    /// Registers `root` and then takes in its branches, as a check wants.
    fn register(&self, root: &Path) {
        for _ in 0..2 {
            let output = self.register_output(root);
            assert!(output.status.success(), "{}", stderr(&output));
        }
    }

    /// Starts a check and returns once it is part way, where it stays until
    /// what is returned is dropped. One the daemon refuses, because it still
    /// has the one before, is started again.
    fn start_held_check(&self, root: &Path) -> (Child, std::fs::File) {
        let pipe = root.join(CONVERTING);
        make_pipe(&pipe);
        let start = || {
            let mut command =
                self.reef_command(&["repo", "migrate", "--check", root.to_str().unwrap()]);
            command.stdout(Stdio::piped()).stderr(Stdio::piped());
            command.spawn().unwrap()
        };
        let mut check = start();
        let held = reached(&pipe, || {
            if check.try_wait().unwrap().is_some() {
                let mut said = String::new();
                let mut stderr = check.stderr.take().unwrap();
                stderr.read_to_string(&mut said).unwrap();
                assert!(said.contains(BUSY), "{said}");
                check = start();
            }
        });
        (check, held)
    }

    /// The daemon's log, all of it.
    fn log(&self) -> String {
        let mut all = String::new();
        for entry in std::fs::read_dir(self.dir().join("state/logs")).unwrap() {
            let path = entry.unwrap().path();
            if path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("daemon")
            {
                let mut file = std::fs::File::open(path).unwrap();
                file.read_to_string(&mut all).unwrap();
            }
        }
        all
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        if let Some(mut daemon) = self.daemon.take() {
            let _ = daemon.kill();
            let _ = daemon.wait();
        }
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !ready() {
        assert!(Instant::now() < deadline, "waited too long for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn make_pipe(at: &Path) {
    mkfifo(at, Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
}

/// Waits until a check is reading the named pipe `at`, and removes it. The
/// check waits there until what is returned is dropped. `meanwhile` runs each
/// time there is no reader yet.
fn reached(at: &Path, mut meanwhile: impl FnMut()) -> std::fs::File {
    let mut options = std::fs::File::options();
    // Opens only once there is a reader.
    options.write(true).custom_flags(libc::O_NONBLOCK);
    let mut writer = None;
    wait_for("the check to reach the pipe", || {
        writer = options.open(at).ok();
        if writer.is_none() {
            meanwhile();
        }
        writer.is_some()
    });
    std::fs::remove_file(at).unwrap();
    writer.unwrap()
}

/// Waits for the check of `root` to end: it holds `.jj` locked until then.
fn wait_for_the_end(root: &Path) {
    let jj = std::fs::File::open(root.join(".jj")).unwrap();
    wait_for("the check to end", || jj.try_lock().is_ok());
}

/// How many checks the daemon has cancelled.
fn cancels(env: &Env) -> usize {
    env.log().matches("cancelling the migration check").count()
}

/// Every file and link of the repository outside staging, `.git` and the
/// working copy included.
fn snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let name = path.strip_prefix(root).unwrap().to_owned();
            let kind = entry.file_type().unwrap();
            if name == Path::new(STAGING) {
                continue;
            }
            if kind.is_dir() {
                files.insert(name, b"directory".to_vec());
                dirs.push(path);
            } else if kind.is_symlink() {
                let target = std::fs::read_link(&path).unwrap();
                files.insert(name, target.into_os_string().into_encoded_bytes());
            } else {
                files.insert(name, std::fs::read(&path).unwrap());
            }
        }
    }
    files
}

#[track_caller]
fn assert_unchanged(before: &BTreeMap<PathBuf, Vec<u8>>, root: &Path) {
    let after = snapshot(root);
    let changed: Vec<_> = before
        .keys()
        .chain(after.keys())
        .filter(|name| before.get(*name) != after.get(*name))
        .collect();
    assert!(changed.is_empty(), "changed: {changed:?}");
}

fn reasons(report: &Value) -> Vec<&str> {
    report["blockers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|blocker| blocker["reason"].as_str().unwrap())
        .collect()
}

#[track_caller]
fn assert_ready(report: &Value) {
    assert_eq!(report["ready"], true, "{report}");
    assert_eq!(report["fully_checked"], true, "{report}");
    assert_eq!(report["experimental"], true, "{report}");
}

fn jj_available() -> bool {
    Command::new("jj")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

#[test]
fn a_colocated_repository_is_checked_and_left_as_it_was() {
    let env = Env::start();
    let root = env.repository("repo", 3);
    env.git(&root, &["tag", "-a", "v1", "-m", "release one"]);
    env.git(&root, &["notes", "add", "-m", "a note"]);
    let before = snapshot(&root);

    let report = env.check(&root);

    // The tag jj has not imported was not read, whatever else was.
    assert_eq!(report["ready"], false, "{report}");
    assert_eq!(reasons(&report), ["GIT_REFS_NOT_IMPORTED"], "{report}");
    // What was converted is still listed, but not everything was.
    assert_eq!(report["fully_checked"], false, "{report}");
    assert_eq!(report["losses"]["annotated_tags"][0], "refs/tags/v1");
    assert_eq!(report["losses"]["note_refs"][0], "refs/notes/commits");
    let unimported = serde_json::json!(["refs/tags/v1"]);
    assert_eq!(report["unimported_git_refs"], unimported, "{report}");
    assert_unchanged(&before, &root);
    assert!(!root.join(STAGING).exists());

    let report = env.follow(&root, &report);
    assert_ready(&report);
    assert_eq!(report["unimported_git_refs"], serde_json::json!([]));
}

// A registered repository is registered again, which takes in what git has.
#[test]
fn registering_again_takes_in_what_git_has_and_writes_no_file() {
    let env = Env::start();
    let root = env.repository("repo", 3);
    env.git(&root, &["branch", "side"]);
    env.git(&root, &["tag", "v1"]);
    std::fs::write(root.join("third"), "three\n").unwrap();
    env.git(&root, &["add", "-A"]);
    env.git(&root, &["commit", "-qm", "third"]);
    std::fs::write(root.join("first"), "edited\n").unwrap();
    let answer = |output: &Output| -> Value {
        assert!(output.status.success(), "{}", stderr(output));
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let files = |root: &Path| {
        let mut files = snapshot(root);
        files.retain(|path, _| !path.starts_with(".jj") && !path.starts_with(".git"));
        files
    };
    let before = files(&root);

    // A moved `HEAD` needs the working copy a `jj` command holds.
    let lock = root.join(".jj/working_copy/working_copy.lock");
    let held = std::fs::File::create(&lock).unwrap();
    held.try_lock().unwrap();
    let busy = env.register_output(&root);
    assert_eq!(busy.status.code(), Some(6), "{}", stderr(&busy));
    assert!(stderr(&busy).contains("try again"), "{}", stderr(&busy));
    drop(held);
    std::fs::remove_file(&lock).unwrap();

    let output = env.register_output(&root);
    let done = answer(&output);
    assert_eq!(done["already_registered"], true, "{done}");
    assert_eq!(done["imported_branches"], 2, "{done}");
    assert_eq!(done["imported_tags"], 1, "{done}");
    assert_eq!(done["imported_head"], true, "{done}");
    let said = "already registered; updated 2 branches, 1 tag and HEAD from git";
    assert!(stderr(&output).contains(said), "{}", stderr(&output));
    assert_eq!(files(&root), before);
    assert_ready(&env.check(&root));

    let output = env.register_output(&root);
    let done = answer(&output);
    assert_eq!(done["imported_branches"], 0, "{done}");
    assert_eq!(done["imported_head"], false, "{done}");
    let said = "already registered; nothing new in git";
    assert!(stderr(&output).contains(said), "{}", stderr(&output));

    // jj sees the new commit under its working copy, and only the edit as a change.
    if jj_available() {
        let mut command = env.prepare(Command::new("jj"));
        let output = command
            .args(["-R", root.to_str().unwrap(), "diff", "--summary"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", stderr(&output));
        assert_eq!(String::from_utf8_lossy(&output.stdout), "M first\n");
    }
}

// `jj` moves git's `HEAD` before it records that it did, holding its lock on
// syncing with git, which registering again takes too.
#[test]
fn register_leaves_git_to_the_jj_command_that_holds_it() {
    let env = Env::start();
    let root = env.repository("repo", 1);
    env.git(&root, &["branch", "side"]);
    std::fs::write(root.join("third"), "three\n").unwrap();
    env.git(&root, &["add", "-A"]);
    env.git(&root, &["commit", "-qm", "third"]);
    let unimported = serde_json::json!(["HEAD", "refs/heads/main", "refs/heads/side"]);
    let lock = root.join(".jj/repo/git_import_export.lock");
    let held = std::fs::File::create(&lock).unwrap();
    held.try_lock().unwrap();

    let busy = env.register_output(&root);
    assert_eq!(busy.status.code(), Some(6), "{}", stderr(&busy));
    assert!(stderr(&busy).contains("syncing"), "{}", stderr(&busy));
    assert_eq!(env.check(&root)["unimported_git_refs"], unimported);
    // Reef's other work takes no lock, and imports the refs as it always has.
    let path = root.to_str().unwrap();
    let created = env.reef(&["ws", "create", "--repo", path]);
    assert!(created.status.success(), "{}", stderr(&created));
    let report = env.check(&root);
    assert_eq!(report["unimported_git_refs"], serde_json::json!(["HEAD"]));

    drop(held);
    std::fs::remove_file(&lock).unwrap();
    let imports_all = || {
        let output = env.register_output(&root);
        assert!(output.status.success(), "{}", stderr(&output));
        let unimported = &env.check(&root)["unimported_git_refs"];
        assert_eq!(*unimported, serde_json::json!([]));
    };
    imports_all();

    // The working copy is needed only where `HEAD` moved: a new branch is taken
    // in while a `jj` command, or a check, holds it.
    env.git(&root, &["branch", "later"]);
    let lock = root.join(".jj/working_copy/working_copy.lock");
    let held = std::fs::File::create(&lock).unwrap();
    held.try_lock().unwrap();
    imports_all();
}

// A branch git deletes takes no working copy with it, and what the import does
// hide it says.
#[test]
fn an_import_keeps_what_a_working_copy_is_on_and_says_what_it_hid() {
    if !jj_available() {
        return;
    }
    let env = Env::start();
    let root = env.repository("repo", 1);
    let jj = |command: &str| {
        env.paste(&format!("cd '{}' && {command}", root.display()));
    };
    let tree = "HEAD^{tree}";
    let alone = env.git(&root, &["commit-tree", "-p", "HEAD", "-m", "alone", tree]);
    env.git(&root, &["update-ref", "refs/heads/alone", &alone]);
    std::fs::write(root.join("work"), "one\n").unwrap();
    jj("jj describe -m work --quiet && jj bookmark set topic -r @ --quiet");
    env.register(&root);
    env.git(&root, &["branch", "-q", "-D", "topic", "alone"]);
    // Not yet snapshotted by anything.
    std::fs::write(root.join("work"), "two\n").unwrap();

    let output = env.register_output(&root);

    assert!(output.status.success(), "{}", stderr(&output));
    // The working copy is not stale, and keeps its commit and its edit.
    jj("jj st 2>status.err && ! grep -qi stale status.err && rm status.err");
    jj("jj log -r @ --no-graph -T description | grep -q work");
    assert_eq!(std::fs::read_to_string(root.join("work")).unwrap(), "two\n");
    let done: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(done["abandoned_commits"], 1, "{done}");
    let said = "hid 1 commit that git no longer reaches";
    assert!(stderr(&output).contains(said), "{}", stderr(&output));
}

// A `HEAD` is history the check did not read until jj has it, wherever git keeps it.
#[test]
fn a_head_jj_has_not_imported_blocks_the_check() {
    if !jj_available() {
        return;
    }
    let env = Env::start();
    let dir = env.dir();
    let commit_in = |at: &Path, file: &str| {
        std::fs::write(at.join(file), "x\n").unwrap();
        env.git(at, &["add", file]);
        env.git(at, &["commit", "-qm", file]);
    };
    let init = |at: &Path| {
        env.paste(&format!(
            "cd '{}' && jj git init --colocate --quiet",
            at.display()
        ));
    };

    // Another jj workspace, which jj makes a git worktree.
    let root = env.repository("repo", 1);
    let side = dir.join("side");
    env.paste(&format!(
        "jj -R '{}' workspace add '{}' --quiet",
        root.display(),
        side.display()
    ));
    env.register(&root);
    assert_ready(&env.check(&root));
    commit_in(&side, "only-in-side");
    let report = env.check(&root);
    assert_eq!(reasons(&report), ["GIT_REFS_NOT_IMPORTED"], "{report}");
    assert_eq!(
        report["unimported_git_refs"],
        serde_json::json!(["HEAD in jj workspace side"])
    );
    let blocker = &report["blockers"][0];
    assert_eq!(blocker["next"], Value::Null, "{report}");
    let message = blocker["message"].as_str().unwrap();
    assert!(message.contains("install"), "{message}");
    let command = message.split('`').find(|part| part.starts_with("jj -R"));
    env.paste(command.unwrap());
    assert_ready(&env.check(&root));

    // `.git` is a file: a git directory kept elsewhere, and a git worktree as the main
    // workspace.
    let separate = dir.join("separate");
    std::fs::create_dir(&separate).unwrap();
    let git_dir = format!("--separate-git-dir={}", dir.join("separate.git").display());
    env.git(&separate, &["init", "-q", "-b", "main", &git_dir]);
    commit_in(&separate, "first");
    init(&separate);
    let base = dir.join("base");
    env.init(&base);
    commit_in(&base, "first");
    let worktree = dir.join("worktree");
    env.git(
        &base,
        &["worktree", "add", "-q", "-b", "of-its-own", "../worktree"],
    );
    env.paste(&format!(
        "cd '{}' && jj git init --git-repo=. --quiet",
        worktree.display()
    ));
    for root in [separate, worktree] {
        env.register(&root);
        assert_ready(&env.check(&root));
        env.git(&root, &["checkout", "-q", "--detach"]);
        commit_in(&root, "only-in-head");
        let report = env.check(&root);
        assert_eq!(reasons(&report), ["GIT_REFS_NOT_IMPORTED"], "{report}");
        assert_eq!(report["unimported_git_refs"], serde_json::json!(["HEAD"]));
        assert_ready(&env.follow(&root, &report));
    }
}

// What jj never imports stays in git, and the report says so.
#[test]
fn what_only_git_holds_is_listed() {
    let env = Env::start();
    let root = env.repository("repo", 1);
    let tree = "HEAD^{tree}";
    let alone = |message: &str| env.git(&root, &["commit-tree", "-p", "HEAD", "-m", message, tree]);
    env.git(&root, &["update-ref", "refs/pull/1/head", &alone("pull")]);
    // A commit the migration has is not left behind, whatever names it.
    env.git(&root, &["update-ref", "refs/pull/2/head", "HEAD"]);
    std::fs::write(root.join("first"), "changed\n").unwrap();
    env.git(&root, &["stash", "-q"]);
    // An operation in progress is not listed, and what it wrote need not read.
    let merged = alone("merged");
    std::fs::write(root.join(".git/MERGE_HEAD"), format!("{merged}\n")).unwrap();
    let mut fetched = format!("{}\t\tbranch 'caf", alone("fetched")).into_bytes();
    fetched.extend_from_slice(b"\xe9' of elsewhere\n");
    std::fs::write(root.join(".git/FETCH_HEAD"), fetched).unwrap();
    // A branch name that is not UTF-8, which this filesystem cannot hold as a file.
    env.git(&root, &["pack-refs", "--all"]);
    let mut packed = std::fs::read(root.join(".git/packed-refs")).unwrap();
    packed.extend_from_slice(alone("unnamed").as_bytes());
    packed.extend_from_slice(b" refs/heads/z\xff\n");
    // Unsorted refs are read one by one.
    let packed: Vec<u8> = packed
        .split_inclusive(|byte| *byte == b'\n')
        .filter(|line| !line.starts_with(b"#"))
        .flatten()
        .copied()
        .collect();
    std::fs::write(root.join(".git/packed-refs"), packed).unwrap();

    let report = env.check(&root);

    assert_ready(&report);
    assert_eq!(
        report["losses"]["git_only_refs"],
        serde_json::json!(["refs/heads/z\u{fffd}", "refs/pull/1/head", "refs/stash"]),
        "{report}"
    );
    assert_eq!(report["losses"]["git_only_ref_count"], 3);
}

// Each blocker's `next` is a step forward, with no `jj` to be had.
#[test]
fn every_next_step_runs_without_jj() {
    let env = Env::start();
    let root = env.dir().join("repo");
    env.init(&root);
    // A batch waiting to fill keeps a landing queued, unless a person waits on it: so
    // an agent proposes and lands.
    let policy = "version = 1\n\n[owners]\nidentities = [\"alice\"]\n\n[landing]\n\
                  checks = \"proposal\"\nbatch_wait = \"10m\"\nbatch_max = 4\n";
    std::fs::write(root.join("reef-policy.toml"), policy).unwrap();
    env.git(&root, &["add", "-A"]);
    env.git(&root, &["commit", "-qm", "first"]);
    env.git(&root, &["branch", "deleted"]);
    env.register(&root);
    let path = root.to_str().unwrap();
    let run = |args: &[&str]| {
        let output = env.reef(args);
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
        String::from_utf8(output.stdout).unwrap()
    };
    let created: Value =
        serde_json::from_str(&run(&["ws", "create", "--repo", path, "-o", "json"])).unwrap();
    let workspace = created["path"].as_str().unwrap().to_owned();
    std::fs::write(Path::new(&workspace).join("added"), "a\n").unwrap();
    run(&["describe", "--workspace", &workspace, "-m", "added"]);
    let agent = ["--actor", "agent", "--workspace", &workspace];
    run(&[&["propose"][..], &agent].concat());
    run(&[&["land", "--no-wait"][..], &agent].concat());
    run(&[
        "job", "submit", "--repo", path, "--kind", "test", "-r", "main",
    ]);
    // A symbolic branch, which jj imports; one named `HEAD`, which it never does; a
    // deleted one; and a commit only another git worktree's `HEAD` has.
    env.git(
        &root,
        &["symbolic-ref", "refs/heads/master", "refs/heads/main"],
    );
    env.git(&root, &["update-ref", "refs/heads/HEAD", "main"]);
    env.git(&root, &["branch", "-q", "-D", "deleted"]);
    env.git(&root, &["worktree", "add", "-q", "--detach", "../other"]);
    let other = env.dir().join("other");
    env.git(&other, &["commit", "-qm", "only here", "--allow-empty"]);
    let first = env.git(&root, &["rev-parse", "main"]);
    let tree = format!("{first}^{{tree}}");
    let instead = env.git(&root, &["commit-tree", "-m", "instead", &tree]);
    env.git(&root, &["replace", &first, &instead]);

    let report = env.check(&root);

    // Each landing's outcome and why, should the queued one be missing.
    let landings = run(&["landing", "list", "--repo", path, "-o", "json"]);
    assert_eq!(
        reasons(&report),
        [
            "WORKSPACES_ACTIVE",
            "MIGRATION_BUSY",
            "MIGRATION_BUSY",
            "GIT_REFS_NOT_IMPORTED",
            "MIGRATION_SOURCE_REPLACED",
        ],
        "{report}\nlandings: {landings}"
    );
    assert_eq!(
        report["unimported_git_refs"],
        serde_json::json!(["refs/heads/deleted", "refs/heads/master"]),
        "{report}"
    );
    // The refusal gone, the converter shows that the worktree's commit is not in.
    let report = env.follow(&root, &report);
    assert_eq!(reasons(&report), ["GIT_REFS_NOT_IMPORTED"], "{report}");
    let message = report["blockers"][0]["message"].as_str().unwrap();
    assert!(message.contains("make a branch"), "{message}");
    // The one command makes the branch and imports it.
    assert_ready(&env.follow(&root, &report));
}

// The check makes a Reef store, which records the git hash of the repository it is made
// from (R4.16), and reads it back.
#[test]
fn a_sha256_repository_is_checked() {
    let env = Env::start();
    let root = env.dir().join("repo");
    std::fs::create_dir(&root).unwrap();
    env.git(
        &root,
        &["init", "-q", "-b", "main", "--object-format=sha256"],
    );
    std::fs::write(root.join("first"), "one\n").unwrap();
    env.git(&root, &["add", "-A"]);
    env.git(&root, &["commit", "-qm", "first"]);
    env.register(&root);

    let report = env.check(&root);

    assert_ready(&report);
}

// The converter's refusals of what git holds name commands that mend it.
#[test]
fn a_refused_source_names_git_commands_that_help() {
    let env = Env::start();
    let dir = env.dir();
    let origin = dir.join("origin");
    env.init(&origin);
    env.git(&origin, &["config", "uploadpack.allowFilter", "true"]);
    for n in 0..3 {
        std::fs::write(origin.join("file"), format!("{n}\n")).unwrap();
        env.git(&origin, &["add", "-A"]);
        env.git(&origin, &["commit", "-qm", "file"]);
    }
    let url = format!("file://{}", origin.display());
    // A shallow source is refused before its remotes are read.
    for (name, flag, refused) in [
        ("shallow", "--depth=1", &["MIGRATION_SOURCE_SHALLOW"][..]),
        (
            "partial",
            "--filter=blob:none",
            &["GIT_REMOTES", "MIGRATION_SOURCE_INCOMPLETE"],
        ),
    ] {
        env.git(&dir, &["clone", "-q", flag, &url, name]);
        let root = dir.join(name);
        env.register(&root);
        let report = env.check(&root);
        assert_eq!(reasons(&report), refused, "{report}");
        let report = env.follow(&root, &report);
        // A clone keeps its remote, which has no next step.
        assert_eq!(reasons(&report), ["GIT_REMOTES"], "{report}");
        assert_eq!(report["fully_checked"], true, "{report}");
    }
}

/// Leaves `bytes` where git keeps the object `id`, as a crash or a bad disk
/// does, or nothing at all.
fn damage(root: &Path, id: &str, bytes: Option<&[u8]>) {
    use std::os::unix::fs::PermissionsExt as _;
    let path = root.join(".git/objects").join(&id[..2]).join(&id[2..]);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    if path.exists() {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    match bytes {
        Some(bytes) => std::fs::write(path, bytes).unwrap(),
        None => std::fs::remove_file(path).unwrap(),
    }
}

// jj takes a branch whose commit it cannot read for deleted, so the check does
// not offer to import it, and an import leaves it.
#[test]
fn a_branch_git_cannot_read_blocks_the_check_and_is_left_by_an_import() {
    let env = Env::start();
    let root = env.repository("repo", 1);
    // A commit on `branch`, on top of `parent`.
    let commit = |branch: &str, parent: &str, message: &str| {
        let tree = "HEAD^{tree}";
        let id = env.git(&root, &["commit-tree", "-p", parent, "-m", message, tree]);
        let name = format!("refs/heads/{branch}");
        env.git(&root, &["update-ref", &name, &id]);
        id
    };
    let blocked = |reason: &str, name: &str| {
        let report = env.check(&root);
        assert_eq!(report["ready"], false, "{report}");
        assert!(reasons(&report).contains(&reason), "{report}");
        let unimported = report["unimported_git_refs"].as_array().unwrap();
        assert!(!unimported.contains(&Value::from(name)), "{report}");
        let blocker = report["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|blocker| blocker["reason"] == reason)
            .unwrap();
        assert!(
            blocker["message"].as_str().unwrap().contains(name),
            "{report}"
        );
        assert!(
            blocker["next"].as_str().unwrap().ends_with(" fsck"),
            "{report}"
        );
    };
    let registered = || -> Value {
        let output = env.register_output(&root);
        assert!(output.status.success(), "{}", stderr(&output));
        serde_json::from_slice(&output.stdout).unwrap()
    };

    // Four commits jj has not seen, the last one damaged, then gone.
    let mut work = "HEAD".to_owned();
    for n in 0..4 {
        work = commit("work", &work, &format!("work {n}"));
    }
    damage(&root, &work, Some(b""));
    blocked("MIGRATION_SOURCE_CORRUPT", "refs/heads/work");
    damage(&root, &work, None);
    blocked("MIGRATION_SOURCE_INCOMPLETE", "refs/heads/work");
    env.git(&root, &["update-ref", "-d", "refs/heads/work"]);

    // Three commits jj has, and a fourth it cannot read.
    let mut kept = "HEAD".to_owned();
    for n in 0..3 {
        kept = commit("kept", &kept, &format!("kept {n}"));
    }
    assert_eq!(registered()["imported_branches"], 1);
    let last = commit("kept", &kept, "kept 3");
    damage(&root, &last, Some(b""));
    blocked("MIGRATION_SOURCE_CORRUPT", "refs/heads/kept");
    let done = registered();
    assert_eq!(done["imported_branches"], 0, "{done}");
    assert_eq!(done["abandoned_commits"], 0, "{done}");
    assert_eq!(
        done["unreadable_refs"],
        serde_json::json!(["refs/heads/kept"])
    );
    blocked("MIGRATION_SOURCE_CORRUPT", "refs/heads/kept");
    if jj_available() {
        env.paste(&format!(
            "cd '{}' && jj log --ignore-working-copy -r kept --no-graph -T commit_id \
             | grep -q {kept}",
            root.display()
        ));
    }
    env.git(&root, &["update-ref", "refs/heads/kept", &kept]);

    // The branch that is checked out.
    std::fs::write(root.join("third"), "three\n").unwrap();
    env.git(&root, &["add", "-A"]);
    env.git(&root, &["commit", "-qm", "third"]);
    let head = env.git(&root, &["rev-parse", "HEAD"]);
    damage(&root, &head, Some(b""));
    blocked("MIGRATION_SOURCE_CORRUPT", "refs/heads/main");
    let done = registered();
    assert_eq!(
        done["unreadable_refs"],
        serde_json::json!(["refs/heads/main"])
    );
    assert_eq!(done["imported_head"], false, "{done}");
    assert_eq!(done["abandoned_commits"], 0, "{done}");
}

// An empty ref file is what a power cut leaves. jj reads branches, remote
// branches and tags, so a broken ref anywhere else changes nothing.
#[test]
fn a_broken_ref_jj_does_not_read_stops_no_command() {
    let keep = "refs/jj/keep/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    for broken in ["refs/stash", "refs/notes/x", "refs/bisect/bad", keep] {
        let env = Env::start();
        let root = env.dir().join("repo");
        env.init(&root);
        let policy = "version = 1\n\n[owners]\nidentities = [\"alice\"]\n\n[landing]\n\
                      checks = \"proposal\"\n";
        std::fs::write(root.join("reef-policy.toml"), policy).unwrap();
        env.git(&root, &["add", "-A"]);
        env.git(&root, &["commit", "-qm", "first"]);
        env.register(&root);
        let path = root.join(".git").join(broken);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "").unwrap();
        let run = |args: &[&str]| {
            let output = env.reef(args);
            assert!(
                output.status.success(),
                "{broken}: {args:?}: {}",
                stderr(&output)
            );
            String::from_utf8(output.stdout).unwrap()
        };
        let path = root.to_str().unwrap();
        let created: Value =
            serde_json::from_str(&run(&["ws", "create", "--repo", path, "-o", "json"])).unwrap();
        let workspace = created["path"].as_str().unwrap().to_owned();
        std::fs::write(Path::new(&workspace).join("added"), "a\n").unwrap();
        run(&["describe", "--workspace", &workspace, "-m", "added"]);
        run(&["propose", "--workspace", &workspace]);
        run(&["land", "--workspace", &workspace]);
        run(&["ws", "release", created["id"].as_str().unwrap()]);
        run(&["repo", "register", path]);
        let report = env.check(&root);
        assert_eq!(report["fully_checked"], true, "{broken}: {report}");
    }
}

// gix cannot read reftable: the check refuses it, and nothing else changes.
#[test]
fn a_reftable_repository_is_refused_by_the_check_alone() {
    let env = Env::start();
    let root = env.dir().join("repo");
    std::fs::create_dir(&root).unwrap();
    let init = env
        .prepare(Command::new("git"))
        .current_dir(&root)
        .args(["init", "-q", "-b", "main", "--ref-format=reftable"])
        .output()
        .unwrap();
    if !init.status.success() {
        return; // A git before 2.45.
    }
    std::fs::write(root.join("first"), "one\n").unwrap();
    env.git(&root, &["add", "-A"]);
    env.git(&root, &["commit", "-qm", "first"]);
    let path = root.to_str().unwrap();
    for args in [
        &["repo", "register", path][..],
        &["ws", "create", "--repo", path],
        &["ws", "run", "--repo", path, "--", "true"],
        // Registered already.
        &["repo", "register", path],
        &["init", path],
    ] {
        let output = env.reef(args);
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
    }

    let report = env.check(&root);

    assert!(
        reasons(&report).contains(&"MIGRATION_SOURCE_UNSUPPORTED"),
        "{report}"
    );
    assert_eq!(report["fully_checked"], false, "{report}");

    // Converted to reftable after jj recorded its branches, which register must not
    // then take for deleted.
    let root = env.repository("converted", 1);
    let migrated = env
        .prepare(Command::new("git"))
        .current_dir(&root)
        .args(["refs", "migrate", "--ref-format=reftable"])
        .output()
        .unwrap();
    if !migrated.status.success() {
        return; // A git before 2.46.
    }
    let output = env.register_output(&root);
    assert!(output.status.success(), "{}", stderr(&output));
    let done: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(done["imported_branches"], 0, "{done}");
    assert_eq!(done["abandoned_commits"], 0, "{done}");
}

// Damage the check cannot see past is named, and each next step leads on.
#[test]
fn what_git_cannot_read_is_named_and_its_next_steps_end() {
    let env = Env::start();
    let root = env.repository("repo", 1);
    let path = root.to_str().unwrap();
    // The `next` of a register that fails.
    let fsck = || {
        let output = env.register_output(&root);
        assert!(!output.status.success(), "{}", stderr(&output));
        let error: Value = serde_json::from_slice(&output.stdout).unwrap();
        let next = error["error"]["next"].as_array().unwrap();
        assert_eq!(next.last().unwrap(), "fsck", "{error}");
    };

    // A ref file a power cut left empty.
    for name in ["refs/heads/cut", "refs/tags/cut"] {
        std::fs::write(root.join(".git").join(name), "").unwrap();
        let report = env.check(&root);
        assert_eq!(reasons(&report), ["MIGRATION_SOURCE_CORRUPT"], "{report}");
        let message = report["blockers"][0]["message"].as_str().unwrap();
        assert!(message.contains(name), "{message}");
        let unimported = report["unimported_git_refs"].as_array().unwrap();
        assert!(unimported.is_empty(), "{report}");
        fsck();
        std::fs::remove_file(root.join(".git").join(name)).unwrap();
    }

    // A damaged commit under a tip that reads: the import is what finds it.
    let tree = "HEAD^{tree}";
    let below = env.git(&root, &["commit-tree", "-p", "HEAD", "-m", "below", tree]);
    let tip = env.git(&root, &["commit-tree", "-p", &below, "-m", "tip", tree]);
    env.git(&root, &["update-ref", "refs/heads/work", &tip]);
    damage(&root, &below, Some(b""));
    let report = env.check(&root);
    assert_eq!(reasons(&report), ["GIT_REFS_NOT_IMPORTED"], "{report}");
    assert_eq!(
        report["blockers"][0]["next"],
        format!("reef repo register {path}")
    );
    fsck();
    env.git(&root, &["update-ref", "-d", "refs/heads/work"]);

    // A detached `HEAD` whose commit does not read.
    env.git(&root, &["checkout", "-q", "--detach"]);
    env.git(&root, &["commit", "-qm", "alone", "--allow-empty"]);
    let head = env.git(&root, &["rev-parse", "HEAD"]);
    damage(&root, &head, Some(b""));
    let report = env.check(&root);
    assert_eq!(reasons(&report), ["MIGRATION_SOURCE_CORRUPT"], "{report}");
    let message = report["blockers"][0]["message"].as_str().unwrap();
    assert!(message.contains("HEAD"), "{message}");
    let output = env.register_output(&root);
    let done: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        done["unreadable_refs"],
        serde_json::json!(["HEAD"]),
        "{done}"
    );

    // `reef init` on a registered repository takes nothing in; registering it
    // again does, and says so.
    env.git(&root, &["checkout", "-q", "main"]);
    env.git(&root, &["branch", "later"]);
    let output = env.reef(&["init", path]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        !stderr(&output).contains("already registered"),
        "{}",
        stderr(&output)
    );
    let output = env.register_output(&root);
    let said = "already registered; updated 1 branch from git";
    assert!(stderr(&output).contains(said), "{}", stderr(&output));
}

// An object that does not read is the converter's to report, if the history needs it.
#[test]
fn a_damaged_object_does_not_end_the_check_unexplained() {
    let env = Env::start();
    let root = env.repository("repo", 1);
    let damage = |id: &str, bytes: &[u8]| damage(&root, id, Some(bytes));

    // As a crash leaves one that nothing names.
    damage("0123456789012345678901234567890123456789", b"");
    assert_ready(&env.check(&root));

    let file = env.git(&root, &["rev-parse", "HEAD:second"]);
    for bytes in [&b""[..], b"not a git object"] {
        damage(&file, bytes);
        let report = env.check(&root);
        assert_eq!(reasons(&report), ["MIGRATION_SOURCE_CORRUPT"], "{report}");
        // It says which object, which `git` cannot mend by itself.
        let next = report["blockers"][0]["next"].as_str().unwrap();
        let output = env
            .prepare(Command::new("sh"))
            .args(["-c", next])
            .output()
            .unwrap();
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            stderr(&output)
        );
        assert!(said.contains(&file), "{next}: {said}");
    }
}

// A recorded directory that is another's is never read, locked or changed.
#[test]
fn a_workspace_directory_that_is_another_repositorys_is_left_alone() {
    if !jj_available() {
        return;
    }
    let env = Env::start();
    let dir = env.dir();
    let add = |root: &Path, path: &Path, more: &str| {
        env.paste(&format!(
            "jj -R '{}' workspace add '{}' --quiet {more}",
            root.display(),
            path.display()
        ));
    };
    // Runs the command the blocker's message gives, then checks again.
    let forget = |root: &Path| {
        let report = env.check(root);
        assert_eq!(reasons(&report), ["WORKSPACE_UNREADABLE"], "{report}");
        let message = report["blockers"][0]["message"].as_str().unwrap();
        let (_, command) = message.split_once("or run `").unwrap();
        env.paste(command.split_once('`').unwrap().0);
        let report = env.check(root);
        assert_ready(&report);
        message.to_owned()
    };

    // A copy of a repository records the directories of the original's workspaces.
    let original = env.repository("original", 1);
    let beside = dir.join("beside");
    add(&original, &beside, "");
    let copy = dir.join("copy");
    env.paste(&format!(
        "cp -R '{}' '{}'",
        original.display(),
        copy.display()
    ));
    env.register(&copy);
    let before = snapshot(&beside);
    // The printed command stopped after its first step: what is printed next
    // puts the file back.
    std::fs::rename(beside.join(".git"), beside.join(".git.reef-aside")).unwrap();
    let message = forget(&copy);
    assert!(
        message.contains("does not name this repository"),
        "{message}"
    );
    assert_eq!(
        snapshot(&beside),
        before,
        "the original's workspace changed"
    );
    env.git(&beside, &["status"]);

    // The directory now holds another repository.
    let root = env.repository("kept", 1);
    let gone = dir.join("gone");
    add(&root, &gone, "");
    std::fs::write(gone.join("work"), "w\n").unwrap();
    env.paste(&format!(
        "jj -R '{}' describe -m 'work that stays' --quiet",
        gone.display()
    ));
    std::fs::remove_dir_all(&gone).unwrap();
    env.init(&gone);
    env.paste(&format!(
        "cd '{}' && jj git init --colocate --quiet",
        gone.display()
    ));
    let before = snapshot(&gone);
    forget(&root);
    assert_eq!(snapshot(&gone), before, "the other repository changed");
    env.paste(&format!(
        "jj -R '{}' log -r 'all()' --ignore-working-copy | grep -q 'work that stays'",
        root.display()
    ));

    // Deleted without `forget`, and another workspace added at the same path.
    let root = dir.join("plain");
    std::fs::create_dir(&root).unwrap();
    env.paste(&format!(
        "cd '{}' && jj git init --no-colocate --quiet && echo a > a",
        root.display()
    ));
    env.register(&root);
    let path = dir.join("reused");
    add(&root, &path, "--name one");
    std::fs::remove_dir_all(&path).unwrap();
    add(&root, &path, "--name two");
    let message = forget(&root);
    assert!(message.contains("now workspace `two`"), "{message}");
}

// Long lists are cut, and say so.
#[test]
fn a_long_list_is_cut_and_says_so() {
    let env = Env::start();
    let root = env.repository("repo", 1);
    for n in 0..130 {
        let name = format!("v{n:03}");
        env.git(&root, &["tag", "-a", &name, "-m", &name]);
    }
    env.register(&root);

    let report = env.check(&root);

    assert_eq!(report["losses"]["annotated_tag_count"], 130);
    let listed = report["losses"]["annotated_tags"].as_array().unwrap();
    assert_eq!(listed.len(), 100);
    let path = root.to_str().unwrap();
    let text = env.reef(&["-o", "text", "repo", "migrate", "--check", path]);
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(text.contains("  and 30 more\n"), "{text}");
    assert!(text.contains("fully checked: yes"), "{text}");
}

/// Writes a commit of `tree` with `parents`, and `headers` after the
/// committer, as plumbing can.
fn raw_commit(
    env: &Env,
    root: &Path,
    tree: &str,
    parents: &[&str],
    headers: &str,
    message: &str,
) -> String {
    let mut commit = format!("tree {tree}\n");
    for parent in parents {
        writeln!(commit, "parent {parent}").unwrap();
    }
    let who = "Reef Test <reef-test@example.com> 1 +0000";
    write!(
        commit,
        "author {who}\ncommitter {who}\n{headers}\n{message}\n"
    )
    .unwrap();
    let args = ["hash-object", "-t", "commit", "-w", "--stdin"];
    git_fed(env, root, &args, &commit)
}

/// `git` with `input` on its standard input.
fn git_fed(env: &Env, root: &Path, args: &[&str], input: &str) -> String {
    let mut command = env.prepare(Command::new("git"));
    let mut child = command
        .current_dir(root)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input.as_bytes()).unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "git {args:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

// A store takes no commit over its limits on parents and tree terms: the
// check names those by their git ids, and stays ready.
#[test]
fn commits_over_a_stores_limits_are_named_by_their_git_ids() {
    let env = Env::start();
    let root = env.repository("repo", 1);
    let path = root.to_str().unwrap();
    let text = || {
        let output = env.reef(&["-o", "text", "repo", "migrate", "--check", path]);
        assert!(output.status.success(), "{}", stderr(&output));
        String::from_utf8(output.stdout).unwrap()
    };
    assert_eq!(env.check(&root)["warnings"], serde_json::json!([]));
    assert!(!text().contains("warning:"));

    // A line of one more commit than a merge may have parents.
    let mut stream = String::new();
    for n in 0..=MAX_COMMIT_PARENTS {
        write!(
            stream,
            "commit refs/heads/line\ncommitter Reef Test <reef-test@example.com> {n} +0000\n\
             data <<END\nline {n}\nEND\n\n"
        )
        .unwrap();
    }
    git_fed(&env, &root, &["fast-import", "--quiet"], &stream);
    let line = env.git(&root, &["rev-list", "line"]);
    let line: Vec<&str> = line.lines().collect();
    let tree = env.git(&root, &["rev-parse", "main^{tree}"]);
    // A conflicted commit as jj writes it to git. The terms repeat one tree,
    // and a store counts each.
    let terms = |count: usize| format!("jj:trees{}\n", format!(" {tree}").repeat(count));
    let commits = [
        ("full", &line[..MAX_COMMIT_PARENTS], String::new()),
        ("merge", &line[..], String::new()),
        ("conflict", &line[..1], terms(MAX_COMMIT_TREES)),
        ("wider", &line[..1], terms(MAX_COMMIT_TREES + 2)),
    ]
    .map(|(branch, parents, headers)| {
        let commit = raw_commit(&env, &root, &tree, parents, &headers, branch);
        env.git(&root, &["branch", branch, &commit]);
        commit
    });
    let [full, merge, conflict, wider] = commits;
    env.register(&root);

    let report = env.check(&root);

    assert_ready(&report);
    assert_eq!(report["fully_checked"], true, "{report}");
    let warnings = report["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{report}");
    let warning = warnings[0].as_str().unwrap();
    for named in [
        format!(
            "{merge} has {} parents (at most {MAX_COMMIT_PARENTS})",
            MAX_COMMIT_PARENTS + 1
        ),
        format!(
            "{wider} has {} trees (at most {MAX_COMMIT_TREES})",
            MAX_COMMIT_TREES + 2
        ),
    ] {
        assert!(warning.contains(&named), "{warning}");
    }
    assert!(
        !warning.contains(&full) && !warning.contains(&conflict),
        "{warning}"
    );
    let text = text();
    assert!(text.contains(&format!("warning: {warning}\n")), "{text}");
    assert!(text.contains("ready:         yes\n"), "{text}");
}

// Through a pipe, progress is a line now and then, and a deadline says it cancelled.
#[test]
fn progress_and_the_deadline_say_what_happens() {
    let env = Env::start();
    let root = env.repository("repo", 3000);
    let path = root.to_str().unwrap();

    let begun = Instant::now();
    let output = env.reef(&["repo", "migrate", "--check", path]);
    let seconds = begun.elapsed().as_secs();
    assert!(output.status.success(), "{}", stderr(&output));
    let said = stderr(&output);
    assert!(said.starts_with("reef: sizing"), "{said}");
    // The first line the daemon sends: the client prints it whenever it comes.
    assert!(said.contains("reef: converting objects: 1000/"), "{said}");
    let lines = u64::try_from(said.lines().count()).unwrap();
    assert!(lines <= 2 + seconds / 5, "{seconds} s: {said}");

    // Held where it first reads the repository, before the converter looks for
    // a cancel, so the deadline passes however fast the machine is. The
    // deadline only has to be long enough for the daemon to get the request.
    let first_read = root.join(".jj/repo/store/type");
    let kind = std::fs::read(&first_read).unwrap();
    std::fs::remove_file(&first_read).unwrap();
    make_pipe(&first_read);
    // A check that was not cancelled stops here, and never ends.
    make_pipe(&root.join(CONVERTING));
    let late = env.reef(&["--timeout", "5s", "repo", "migrate", "--check", path]);
    assert_eq!(late.status.code(), Some(6), "{}", stderr(&late));
    assert!(
        stderr(&late).contains("it was cancelled"),
        "{}",
        stderr(&late)
    );
    let mut held = reached(&first_read, || ());
    // A file again for what reads it later.
    std::fs::write(&first_read, &kind).unwrap();
    wait_for("the daemon to cancel", || cancels(&env) == 1);
    held.write_all(&kind).unwrap();
    drop(held);
    wait_for_the_end(&root);
    assert!(!root.join(STAGING).exists());
}

#[test]
fn a_repository_that_is_not_colocated_is_checked_and_left_as_it_was() {
    let env = Env::start();
    let root = env.repository("repo", 3);
    let output = env.reef(&["repo", "forget", root.to_str().unwrap()]);
    assert!(output.status.success(), "{}", stderr(&output));
    std::fs::rename(root.join(".git"), root.join(".jj/repo/store/git")).unwrap();
    std::fs::write(root.join(".jj/repo/store/git_target"), "git").unwrap();
    env.register(&root);
    let before = snapshot(&root);

    let report = env.check(&root);

    assert_ready(&report);
    assert_unchanged(&before, &root);
    assert!(!root.join(STAGING).exists());
}

#[test]
fn what_stands_in_the_way_is_listed_and_its_next_steps_run() {
    let env = Env::start();
    let root = env.repository("repo", 3);
    let created = env.reef(&["ws", "create", "--repo", root.to_str().unwrap()]);
    assert!(created.status.success(), "{}", stderr(&created));
    let submitted = env.reef(&[
        "job",
        "submit",
        "--repo",
        root.to_str().unwrap(),
        "--kind",
        "test",
        "-r",
        "main",
    ]);
    assert!(submitted.status.success(), "{}", stderr(&submitted));
    env.git(
        &root,
        &["remote", "add", "origin", "https://example.invalid/x"],
    );
    // A converter refusal: a replace ref on an object the history reaches.
    let first = env.git(&root, &["rev-parse", "main~1"]);
    let tree = format!("{first}^{{tree}}");
    let other = env.git(&root, &["commit-tree", "-m", "other", &tree]);
    env.git(&root, &["replace", &first, &other]);
    let before = snapshot(&root);

    let report = env.check(&root);

    assert_eq!(report["ready"], false, "{report}");
    assert_eq!(report["fully_checked"], false, "{report}");
    assert_eq!(report["losses"], Value::Null);
    assert_eq!(
        reasons(&report),
        [
            "WORKSPACES_ACTIVE",
            "MIGRATION_BUSY",
            "GIT_REMOTES",
            "MIGRATION_SOURCE_REPLACED"
        ],
        "{report}"
    );
    assert_unchanged(&before, &root);
    assert!(!root.join(STAGING).exists());

    let report = env.follow(&root, &report);
    assert_eq!(reasons(&report), ["GIT_REMOTES"], "{report}");
    assert_eq!(report["fully_checked"], true, "{report}");
}

// Git takes a tree whose entries are out of order; Reef cannot write it again.
#[test]
fn a_commit_that_loses_its_git_id_is_listed_with_what_that_means() {
    let env = Env::start();
    let root = env.dir().join("repo");
    std::fs::create_dir(&root).unwrap();
    env.git(&root, &["init", "-q", "-b", "main"]);
    let file = reef_testing::git::blob(&root, b"one\n");
    let tree =
        reef_testing::git::raw_tree(&root, &[("100644", b"b", &file), ("100644", b"a", &file)]);
    let commit = env.git(&root, &["commit-tree", "-m", "unsorted", &tree]);
    env.git(&root, &["update-ref", "refs/heads/main", &commit]);
    env.git(&root, &["reset", "-q", "--hard"]);
    env.register(&root);

    let report = env.check(&root);

    assert_ready(&report);
    // The working copy's commit has the same tree, so it is listed too.
    let listed = report["losses"]["unresolved_commits"].as_array().unwrap();
    assert!(listed.contains(&Value::from(commit.clone())), "{report}");
    let note = report["losses"]["unresolved_commits_note"]
        .as_str()
        .unwrap();
    assert!(note.contains("would refuse them"), "{note}");
    let path = root.to_str().unwrap();
    let text = env.reef(&["-o", "text", "repo", "migrate", "--check", path]);
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(text.contains(&commit) && text.contains(note), "{text}");
}

#[test]
fn what_another_process_holds_stops_the_check() {
    let env = Env::start();
    let root = env.repository("repo", 1);
    let before = snapshot(&root);

    // A `jj` command at work in the user's workspace.
    let lock = root.join(".jj/working_copy/working_copy.lock");
    let held = std::fs::File::create(&lock).unwrap();
    held.try_lock().unwrap();
    let report = env.check(&root);
    assert_eq!(reasons(&report), ["WORKSPACE_BUSY"], "{report}");
    assert_eq!(report["fully_checked"], false);
    drop(held);
    std::fs::remove_file(&lock).unwrap();
    assert_ready(&env.check(&root));
    assert_unchanged(&before, &root);

    // Another daemon's workspace on the same repository.
    let other = Env::start();
    other.register(&root);
    let path = root.to_str().unwrap();
    let created = other.reef(&["ws", "create", "--repo", path]);
    assert!(created.status.success(), "{}", stderr(&created));
    let report = env.check(&root);
    assert_eq!(reasons(&report), ["UNKNOWN_REEF_WORKSPACE"], "{report}");
    let message = report["blockers"][0]["message"].as_str().unwrap();
    assert!(message.contains("install it from"), "{message}");
    if jj_available() {
        let (_, command) = message.split_once("or run `").unwrap();
        env.paste(command.split_once('`').unwrap().0);
        assert_ready(&env.check(&root));
    }
}

#[test]
fn only_a_check_is_answered() {
    let env = Env::start();
    let root = env.repository("repo", 1);
    let before = snapshot(&root);

    let output = env.reef(&["repo", "migrate", root.to_str().unwrap()]);

    assert_eq!(output.status.code(), Some(9), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("no command migrates a repository yet"),
        "{}",
        stderr(&output)
    );
    assert_unchanged(&before, &root);

    // A repository Reef does not know is not registered on the way.
    let other = env.dir().join("other");
    std::fs::create_dir(&other).unwrap();
    env.git(&other, &["init", "-q"]);
    let output = env.reef(&["repo", "migrate", "--check", other.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    assert!(!other.join(".jj").exists());
}

// A check that ends early, however it ends, leaves the repository and no
// staging, and the next one runs.
#[test]
fn an_interrupted_check_leaves_the_repository_as_it_was() {
    let mut env = Env::start();
    let root = env.repository("repo", 1);
    let before = snapshot(&root);
    let client = |child: &Child| Pid::from_raw(i32::try_from(child.id()).unwrap());

    // Cancelled, and gone without a word.
    for (round, signal) in [Signal::SIGINT, Signal::SIGKILL].into_iter().enumerate() {
        let (mut check, held) = env.start_held_check(&root);
        kill(client(&check), signal).unwrap();
        check.wait().unwrap();
        wait_for("the daemon to cancel", || cancels(&env) == round + 1);
        drop(held);
        wait_for_the_end(&root);
        assert!(!root.join(STAGING).exists());
        assert_unchanged(&before, &root);
    }
    assert_ready(&env.check(&root));

    // The daemon stopping.
    let (mut check, held) = env.start_held_check(&root);
    kill(env.daemon_pid(), Signal::SIGTERM).unwrap();
    wait_for("the daemon to cancel", || cancels(&env) == 3);
    drop(held);
    env.daemon.take().unwrap().wait().unwrap();
    // Nobody cancelled it, and it may be run again.
    assert_eq!(check.wait().unwrap().code(), Some(6));
    assert_unchanged(&before, &root);
    assert!(!root.join(STAGING).exists());
    env.start_daemon();

    // The daemon killed: staging stays, with jj's lock file as a killed `jj`
    // leaves it, and the next check removes both.
    let (mut check, _held) = env.start_held_check(&root);
    kill(env.daemon_pid(), Signal::SIGKILL).unwrap();
    env.daemon.take().unwrap().wait().unwrap();
    check.wait().unwrap();
    assert!(root.join(STAGING).exists());
    let mut with_lock = before.clone();
    with_lock.insert(
        PathBuf::from(".jj/working_copy/working_copy.lock"),
        Vec::new(),
    );
    assert_unchanged(&with_lock, &root);
    env.start_daemon();
    assert_ready(&env.check(&root));
    assert!(!root.join(STAGING).exists());
    assert_unchanged(&before, &root);
}

#[test]
fn two_checks_do_not_run_at_once() {
    let env = Env::start();
    let root = env.repository("repo", 1);
    let before = snapshot(&root);
    let path = root.to_str().unwrap();

    let (mut first, held) = env.start_held_check(&root);
    let second = env.reef(&["repo", "migrate", "--check", path]);
    assert!(!second.status.success());
    assert!(
        stderr(&second).contains("maintenance in progress (a migration check)"),
        "{}",
        stderr(&second)
    );
    drop(held);
    let status = first.wait().unwrap();
    assert!(status.success());

    // Another daemon's run holds the repository itself.
    let held = std::fs::File::open(root.join(".jj")).unwrap();
    held.try_lock().unwrap();
    let refused = env.reef(&["repo", "migrate", "--check", path]);
    assert!(!refused.status.success());
    let error: Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert_eq!(error["error"]["reason"], "MIGRATION_IN_PROGRESS", "{error}");
    drop(held);
    assert_ready(&env.check(&root));
    assert_unchanged(&before, &root);
}

#[cfg(target_os = "macos")]
mod small_volume {
    use std::io::{BufRead as _, BufReader};

    use super::*;

    /// Starts a check and returns once the converter is under way, and still
    /// running.
    fn start_check(env: &Env, root: &Path) -> Child {
        let mut command = env.reef_command(&["repo", "migrate", "--check", root.to_str().unwrap()]);
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
        let started = lines
            .by_ref()
            .map(Result::unwrap)
            .find(|line| line.contains("converting"));
        let started = started.unwrap_or_default();
        assert!(started.contains("converting objects: 1000/"), "{started}");
        // Drained, so the client never blocks on a full pipe.
        std::thread::spawn(move || lines.for_each(drop));
        child
    }

    fn hdiutil(args: &[&std::ffi::OsStr]) {
        let output = Command::new("hdiutil").args(args).output().unwrap();
        assert!(output.status.success(), "hdiutil: {}", stderr(&output));
    }

    struct Volume(PathBuf);

    impl Volume {
        fn mount(dir: &Path, size: &str) -> Self {
            let at = dir.join("volume");
            std::fs::create_dir(&at).unwrap();
            Self::mount_at(&dir.join("volume.dmg"), at, size)
        }

        /// Mounts a new volume in the image `image` on the directory `at`.
        fn mount_at(image: &Path, at: PathBuf, size: &str) -> Self {
            Self::mount_as(image, at, size, "HFS+")
        }

        fn mount_as(image: &Path, at: PathBuf, size: &str, filesystem: &str) -> Self {
            let args = ["create", "-size", size, "-fs", filesystem, "-quiet"];
            let mut args: Vec<_> = args.iter().map(std::ffi::OsStr::new).collect();
            args.push(image.as_os_str());
            hdiutil(&args);
            hdiutil(&[
                "attach".as_ref(),
                "-nobrowse".as_ref(),
                "-quiet".as_ref(),
                "-mountpoint".as_ref(),
                at.as_os_str(),
                image.as_os_str(),
            ]);
            Self(at)
        }

        /// Writes a file until less than `left` bytes are free.
        fn fill(&self, left: u64) -> PathBuf {
            let path = self.0.join("filler");
            let mut file = std::fs::File::create(&path).unwrap();
            let block = vec![0x5a; 1 << 20];
            loop {
                let stat = nix::sys::statvfs::statvfs(&self.0).unwrap();
                // macOS: 32-bit block counts.
                let free = u64::from(stat.blocks_available()) * stat.fragment_size();
                if free < left {
                    break;
                }
                let size = usize::try_from((free - left) / 2)
                    .unwrap()
                    .clamp(4096, block.len());
                if file.write_all(&block[..size]).is_err() {
                    break;
                }
            }
            file.sync_all().unwrap();
            path
        }
    }

    impl Drop for Volume {
        fn drop(&mut self) {
            let _ = Command::new("hdiutil")
                .args(["detach".as_ref(), "-force".as_ref(), self.0.as_os_str()])
                .output();
        }
    }

    #[test]
    fn a_full_volume_stops_the_check_and_loses_nothing() {
        let env = Env::start();
        let volume = Volume::mount(&env.dir(), "64m");
        let root = volume.0.join("repo");
        env.init(&root);
        for n in 0..3000 {
            std::fs::write(root.join(format!("f{n}")), format!("file {n}\n")).unwrap();
        }
        env.git(&root, &["add", "-A"]);
        env.git(&root, &["commit", "-qm", "files"]);
        env.register(&root);
        let before = snapshot(&root);

        // Too little to start.
        let filler = volume.fill(256 << 10);
        let report = env.check(&root);
        assert_eq!(reasons(&report), ["LOW_DISK_SPACE"], "{report}");
        assert_eq!(report["fully_checked"], false);
        assert_unchanged(&before, &root);

        // Not one byte, not even for jj's lock files.
        let rest = fill_up(&volume.0);
        let report = env.check(&root);
        assert_eq!(reasons(&report), ["LOW_DISK_SPACE"], "{report}");
        assert_unchanged(&before, &root);
        std::fs::remove_dir_all(rest).unwrap();
        std::fs::remove_file(filler).unwrap();

        // Under the larger figure and over the smaller: it warns, and converts.
        let report = env.check(&root);
        let size = |field: &str| report[field].as_u64().unwrap();
        let (required, recommended) = (size("required_bytes"), size("recommended_bytes"));
        assert!(required < recommended, "{report}");
        assert_eq!(report["warnings"], serde_json::json!([]), "{report}");
        // Near the larger, which is ample: staging takes under half of it here.
        let filler = volume.fill(recommended - (recommended - required) / 16);
        let report = env.check(&root);
        let warning = report["warnings"][0].as_str().unwrap_or_default();
        assert!(warning.contains("may take up to"), "{report}");
        assert_ready(&report);
        std::fs::remove_file(filler).unwrap();

        // Full while it converts: the check is held while the volume fills. With
        // this much left the staging store most often runs out as it writes
        // objects; with much less or more, its database is what says so.
        let (mut check, held) = env.start_held_check(&root);
        let filler = volume.fill(256 << 10);
        drop(held);
        let status = check.wait().unwrap();
        let mut said = String::new();
        check
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut said)
            .unwrap();
        // The answer, not an error, with the whole chain down to why.
        assert!(status.success(), "{said}");
        let report: Value = serde_json::from_str(&said).unwrap();
        assert_eq!(reasons(&report), ["LOW_DISK_SPACE"], "{report}");
        let message = report["blockers"][0]["message"].as_str().unwrap();
        assert!(
            message.contains("No space left") || message.contains("disk is full"),
            "{said}"
        );
        assert!(!root.join(STAGING).exists(), "{said}");
        std::fs::remove_file(filler).unwrap();
        assert_unchanged(&before, &root);
        assert_ready(&env.check(&root));
    }

    /// Writes files in a new directory of `volume` until not one more byte goes in.
    fn fill_up(volume: &Path) -> PathBuf {
        let dir = volume.join("rest");
        std::fs::create_dir(&dir).unwrap();
        let mut block = vec![0x5a; 1 << 16];
        for n in 0.. {
            let written = std::fs::write(dir.join(n.to_string()), &block);
            if written.is_err() {
                let _ = std::fs::remove_file(dir.join(n.to_string()));
                if block.len() == 1 {
                    break;
                }
                block.truncate(block.len() / 2);
            }
        }
        dir
    }

    // APFS says it has room when not one more file can be made.
    #[test]
    fn a_completely_full_apfs_volume_is_too_little_space() {
        let env = Env::start();
        let at = env.dir().join("apfs");
        std::fs::create_dir(&at).unwrap();
        let volume = Volume::mount_as(&env.dir().join("apfs.dmg"), at, "64m", "APFS");
        let root = volume.0.join("repo");
        env.init(&root);
        for n in 0..300 {
            std::fs::write(root.join(format!("f{n}")), format!("file {n}\n")).unwrap();
        }
        env.git(&root, &["add", "-A"]);
        env.git(&root, &["commit", "-qm", "files"]);
        env.register(&root);
        let before = snapshot(&root);
        fill_up(&volume.0);

        let report = env.check(&root);

        assert_eq!(reasons(&report), ["LOW_DISK_SPACE"], "{report}");
        assert_unchanged(&before, &root);
    }

    // An external disk pulled out during a check: the check fails, the daemon does not.
    #[test]
    fn losing_the_volume_during_a_check_does_not_kill_the_daemon() {
        let env = Env::start();
        // The converter is held while the volume goes, at different points.
        for (round, pause) in [0, 150, 300, 450].into_iter().enumerate() {
            let at = env.dir().join(format!("volume-{round}"));
            std::fs::create_dir(&at).unwrap();
            let image = env.dir().join(format!("volume-{round}.dmg"));
            let volume = Volume::mount_at(&image, at, "128m");
            let root = volume.0.join("repo");
            env.init(&root);
            for n in 0..3000 {
                std::fs::write(root.join(format!("f{n}")), format!("file {n}\n")).unwrap();
            }
            env.git(&root, &["add", "-A"]);
            env.git(&root, &["commit", "-qm", "files"]);
            env.register(&root);

            let mut check = start_check(&env, &root);
            std::thread::sleep(Duration::from_millis(pause));
            drop(volume);
            check.wait().unwrap();

            let listed = env.reef(&["repo", "list"]);
            assert!(
                listed.status.success(),
                "round {round}: {}",
                stderr(&listed)
            );
            let forgot = env.reef(&["repo", "forget", root.to_str().unwrap()]);
            assert!(forgot.status.success(), "{}", stderr(&forgot));
        }
    }

    // `.jj/repo` on a volume of its own: a swap could not rename within `.jj`.
    #[test]
    fn a_repository_split_across_volumes_is_refused() {
        let env = Env::start();
        let root = env.repository("repo", 1);
        let repo = root.join(".jj/repo");
        let aside = env.dir().join("aside");
        std::fs::rename(&repo, &aside).unwrap();
        std::fs::create_dir(&repo).unwrap();
        let _volume = Volume::mount_at(&env.dir().join("split.dmg"), repo.clone(), "64m");
        env.paste(&format!(
            "cp -R '{}/.' '{}'",
            aside.display(),
            repo.display()
        ));

        let report = env.check(&root);

        assert_eq!(reasons(&report), ["OTHER_VOLUME"], "{report}");
        assert_eq!(report["fully_checked"], false);
    }
}
