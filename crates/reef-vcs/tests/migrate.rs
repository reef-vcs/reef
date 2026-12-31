//! `reef repo migrate --check` (R4.03 PR 9e-2) with the real binaries: it
//! says what stands in the way, its printed next steps run, and it leaves
//! the repository byte for byte as it was, however it ends.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]

mod common;

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Read as _};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde_json::Value;
use tempfile::TempDir;

const STAGING: &str = ".jj/repo.migrating";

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

    /// The check's report on `root`.
    fn check(&self, root: &Path) -> Value {
        let output = self.reef(&["repo", "migrate", "--check", root.to_str().unwrap()]);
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

    fn register(&self, root: &Path) {
        let output = self.reef(&["repo", "register", root.to_str().unwrap()]);
        assert!(output.status.success(), "{}", stderr(&output));
    }

    /// Starts a check and returns once the converter is under way.
    fn start_check(&self, root: &Path) -> Child {
        let mut command =
            self.reef_command(&["repo", "migrate", "--check", root.to_str().unwrap()]);
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
        let started = lines.next().map(Result::unwrap).unwrap_or_default();
        assert!(started.contains("converting objects: 1000/"), "{started}");
        // Drained, so the client never blocks on a full pipe.
        std::thread::spawn(move || lines.for_each(drop));
        child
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
    assert_eq!(report["converted"], true, "{report}");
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

    assert_ready(&report);
    assert_eq!(report["losses"]["annotated_tags"][0], "refs/tags/v1");
    assert_eq!(report["losses"]["note_refs"][0], "refs/notes/commits");
    // Registering imports git's `HEAD` alone, so what git has is reported,
    // not imported.
    let unimported = serde_json::json!(["refs/heads/main", "refs/tags/v1"]);
    assert_eq!(report["unimported_git_refs"], unimported, "{report}");
    assert_unchanged(&before, &root);
    assert!(!root.join(STAGING).exists());

    if jj_available() {
        env.paste(report["next"].as_str().unwrap());
        let report = env.check(&root);
        assert_eq!(report["unimported_git_refs"], serde_json::json!([]));
        assert_eq!(report["next"], Value::Null);
    }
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
    assert_eq!(report["converted"], false, "{report}");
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

    for blocker in report["blockers"].as_array().unwrap() {
        if let Some(next) = blocker["next"].as_str() {
            env.paste(next);
        }
    }
    let report = env.check(&root);
    assert_eq!(reasons(&report), ["GIT_REMOTES"], "{report}");
    assert_eq!(report["converted"], true, "{report}");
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
    assert_eq!(report["converted"], false);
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
    let root = env.repository("repo", 3000);
    let before = snapshot(&root);
    let client = |child: &Child| Pid::from_raw(i32::try_from(child.id()).unwrap());

    // Cancelled, and gone without a word.
    for (round, signal) in [Signal::SIGINT, Signal::SIGKILL].into_iter().enumerate() {
        let mut check = env.start_check(&root);
        kill(client(&check), signal).unwrap();
        check.wait().unwrap();
        wait_for("the daemon to cancel", || {
            env.log().matches("cancelling the migration check").count() == round + 1
                && !root.join(STAGING).exists()
        });
        assert_unchanged(&before, &root);
    }
    assert_ready(&env.check(&root));

    // The daemon stopping.
    let mut check = env.start_check(&root);
    kill(env.daemon_pid(), Signal::SIGTERM).unwrap();
    env.daemon.take().unwrap().wait().unwrap();
    check.wait().unwrap();
    assert_unchanged(&before, &root);
    assert!(!root.join(STAGING).exists());
    env.start_daemon();

    // The daemon killed: staging stays, with jj's lock file as a killed `jj`
    // leaves it, and the next check removes both.
    let mut check = env.start_check(&root);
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
    let root = env.repository("repo", 3000);
    let before = snapshot(&root);
    let path = root.to_str().unwrap();

    let mut first = env.start_check(&root);
    let second = env.reef(&["repo", "migrate", "--check", path]);
    assert!(!second.status.success());
    assert!(
        stderr(&second).contains("maintenance in progress (a migration check)"),
        "{}",
        stderr(&second)
    );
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
    use std::io::Write as _;

    use super::*;

    fn hdiutil(args: &[&std::ffi::OsStr]) {
        let output = Command::new("hdiutil").args(args).output().unwrap();
        assert!(output.status.success(), "hdiutil: {}", stderr(&output));
    }

    struct Volume(PathBuf);

    impl Volume {
        fn mount(dir: &Path, size: &str) -> Self {
            let image = dir.join("volume.dmg");
            let at = dir.join("volume");
            std::fs::create_dir(&at).unwrap();
            let args = ["create", "-size", size, "-fs", "HFS+", "-quiet"];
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
        assert_eq!(report["converted"], false);
        assert_unchanged(&before, &root);
        std::fs::remove_file(filler).unwrap();

        // Full while it converts: the daemon is held while the volume fills.
        let mut check = env.start_check(&root);
        kill(env.daemon_pid(), Signal::SIGSTOP).unwrap();
        let filler = volume.fill(64 << 10);
        kill(env.daemon_pid(), Signal::SIGCONT).unwrap();
        let status = check.wait().unwrap();
        let mut said = String::new();
        check
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut said)
            .unwrap();
        // The whole chain, down to why.
        assert!(!status.success(), "{said}");
        assert!(
            said.contains("No space left") || said.contains("disk is full"),
            "{said}"
        );
        assert!(!root.join(STAGING).exists(), "{said}");
        std::fs::remove_file(filler).unwrap();
        assert_unchanged(&before, &root);
        assert_ready(&env.check(&root));
    }
}
