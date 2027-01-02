//! Fetching where no git program is installed (R4.14, ADR 0070), and the
//! same fetches through git: the daemon runs as its own process with an empty
//! `HOME`, with git on its `PATH` or without, against local smart HTTP, TLS
//! and SSH servers. The test itself uses git to build what is served and to
//! check what was fetched; each test prints a note and returns when git is
//! not on `PATH`.
//!
//! These tests pin what Reef's own git code does. Of git's engine they ask
//! only what holds in every version of git Reef supports: the fetch works,
//! or is refused, and no password goes where it should not. What it asks a
//! helper, what it sends first and why it fails are git's and libcurl's own.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]
#![allow(clippy::print_stderr, reason = "a skip note when git is missing")]

mod processes;
mod smart_http;

use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use reef_api::v1::{self, FetchGitRemoteRequest, GetChangeRequest, IfNotJj};
use reef_daemon::client::{Client, ClientError};
use reef_testing::git::init_repo;
use smart_http::{Mode, SmartHttp};

const GUARD: &str = env!("CARGO_BIN_EXE_reef-test-git-guard");

/// A password no error, log or database row may hold.
const SECRET: &str = "made-up-fetch-password";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Engine {
    /// The daemon finds git.
    Git,
    /// It finds none, and runs Reef's own code.
    Own,
}

const ENGINES: [Engine; 2] = [Engine::Git, Engine::Own];

fn has_git() -> bool {
    let found = Command::new("git").arg("--version").output().is_ok();
    if !found {
        eprintln!("skipping: git is not on PATH");
    }
    found
}

/// The test's own git, which builds what the daemon fetches from and checks
/// what it fetched.
fn git(dir: &Path, args: &[&str]) -> String {
    git_with(dir, args, None)
}

fn git_with(dir: &Path, args: &[&str], input: Option<&str>) -> String {
    let mut child = Command::new("git")
        .arg("--git-dir")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Robin")
        .env("GIT_AUTHOR_EMAIL", "robin@example.com")
        .env("GIT_COMMITTER_NAME", "Robin")
        .env("GIT_COMMITTER_EMAIL", "robin@example.com")
        // The same commits for both engines.
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.unwrap_or_default().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .trim_end()
        .to_owned()
}

fn script(path: &Path, body: &str) {
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// The first `name` on the test's own `PATH`.
fn found(name: &str) -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
        .unwrap()
}

/// What a daemon is started with beside its engine.
#[derive(Default)]
struct Setup {
    env: Vec<(String, String)>,
    config: String,
}

/// A `reef-daemon` process with `reef` beside it, as an install has them.
struct Daemon {
    tmp: tempfile::TempDir,
    child: Child,
    client: Client,
    /// The variables it runs with, and no others.
    env: Vec<(String, String)>,
}

impl Daemon {
    async fn start(engine: Engine, setup: &Setup) -> Daemon {
        let tmp = tempfile::Builder::new()
            .prefix("reef-")
            .tempdir_in(reef_daemon::testing::short_tmp())
            .unwrap();
        let bin = tmp.path().join("bin");
        let home = tmp.path().join("home");
        let tools = tmp.path().join("tools");
        for dir in [&bin, &home, &tools] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::copy(env!("CARGO_BIN_EXE_reef-daemon"), bin.join("reef-daemon")).unwrap();
        std::fs::copy(GUARD, bin.join("reef")).unwrap();
        // The tests' own programs and what they use, and with git's engine
        // git and ssh beside them.
        std::os::unix::fs::symlink("/bin/cat", tools.join("cat")).unwrap();
        if engine == Engine::Git {
            std::os::unix::fs::symlink(found("git"), tools.join("git")).unwrap();
        }
        let mut path = tools.display().to_string();
        if engine == Engine::Git {
            path = format!("{path}:/usr/bin:/bin");
        }
        std::fs::write(
            tmp.path().join("config.toml"),
            format!(
                "[identity]\nname = \"Pat Example\"\nemail = \"pat@example.com\"\n{}",
                setup.config
            ),
        )
        .unwrap();
        let shown = |path: PathBuf| path.display().to_string();
        let mut env = vec![
            ("HOME".to_owned(), shown(home)),
            ("PATH".to_owned(), path),
            ("GIT_CONFIG_NOSYSTEM".to_owned(), "1".to_owned()),
            ("REEF_STATE_DIR".to_owned(), shown(tmp.path().join("state"))),
            (
                "REEF_SOCKET".to_owned(),
                shown(tmp.path().join("daemon.sock")),
            ),
            (
                "REEF_CONFIG".to_owned(),
                shown(tmp.path().join("config.toml")),
            ),
        ];
        let in_tmp = shown(tmp.path().to_owned());
        env.extend(
            setup
                .env
                .iter()
                .map(|(name, value)| (name.clone(), value.replace("{tmp}", &in_tmp))),
        );
        let (child, client) = Daemon::run(tmp.path(), &env).await;
        Daemon {
            tmp,
            child,
            client,
            env,
        }
    }

    async fn run(tmp: &Path, env: &[(String, String)]) -> (Child, Client) {
        let log = std::fs::File::create(tmp.join("daemon.stderr")).unwrap();
        let mut child = Command::new(tmp.join("bin/reef-daemon"))
            .env_clear()
            .envs(env.iter().map(|(name, value)| (name, value)))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();
        let socket = tmp.join("daemon.sock");
        let deadline = Instant::now() + Duration::from_secs(60);
        let client = loop {
            if let Ok(client) = Client::connect(&socket).await {
                break client;
            }
            assert!(
                child.try_wait().unwrap().is_none() && Instant::now() < deadline,
                "the daemon did not start: {}",
                std::fs::read_to_string(tmp.join("daemon.stderr")).unwrap()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        (child, client)
    }

    /// Starts one again where this one ended.
    async fn restart(&mut self) {
        let _ = self.child.wait();
        (self.child, self.client) = Daemon::run(self.tmp.path(), &self.env).await;
    }

    /// Stops the daemon, so its log and database are whole.
    fn stop(&mut self) {
        let pid = nix::unistd::Pid::from_raw(i32::try_from(self.child.id()).unwrap());
        let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM);
        let _ = self.child.wait();
    }

    /// Whether any file the daemon wrote, or its standard error, holds
    /// `needle`, the repository and what the test itself wrote left out.
    fn wrote(&self, needle: &str) -> Vec<PathBuf> {
        fn walk(dir: &Path, needle: &[u8], found: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                let kind = entry.file_type().unwrap();
                if kind.is_dir() {
                    walk(&path, needle, found);
                } else if kind.is_file()
                    && std::fs::read(&path)
                        .is_ok_and(|bytes| bytes.windows(needle.len()).any(|w| w == needle))
                {
                    found.push(path);
                }
            }
        }
        let mut found = Vec::new();
        walk(
            &self.tmp.path().join("state"),
            needle.as_bytes(),
            &mut found,
        );
        let stderr = self.tmp.path().join("daemon.stderr");
        if std::fs::read_to_string(&stderr).unwrap().contains(needle) {
            found.push(stderr);
        }
        found
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A registered repository whose `origin` is a server of its own, `main` on
/// both.
struct Fixture {
    daemon: Daemon,
    repo: String,
    /// The repository's git directory.
    store: PathBuf,
    /// The bare repository served.
    remote: PathBuf,
    server: SmartHttp,
}

impl Fixture {
    async fn new(engine: Engine) -> Fixture {
        Fixture::with(engine, &Setup::default()).await
    }

    async fn with(engine: Engine, setup: &Setup) -> Fixture {
        let daemon = Daemon::start(engine, setup).await;
        let tmp = daemon.tmp.path().to_owned();
        let root = tmp.join("repo");
        std::fs::create_dir_all(&root).unwrap();
        init_repo(&root, &[("README.md", "hello\n")]);
        let store = root.join(".git");
        let served = tmp.join("served");
        std::fs::create_dir_all(&served).unwrap();
        let remote = served.join("remote.git");
        git(
            &store,
            &[
                "clone",
                "--quiet",
                "--bare",
                root.to_str().unwrap(),
                remote.to_str().unwrap(),
            ],
        );
        let http = SmartHttp::start(&served);
        git(
            &store,
            &["remote", "add", "origin", &http.url("remote.git")],
        );
        // Nothing of the machine's: the git installation may name a helper
        // that keeps what it is given.
        git(&store, &["config", "credential.helper", ""]);
        let registered = daemon
            .client
            .register_repository(&root, IfNotJj::InitAlongsideGit)
            .await
            .unwrap();
        Fixture {
            repo: registered.repository.unwrap().id,
            daemon,
            store,
            remote,
            server: http,
        }
    }

    fn config(&self, key: &str, value: &str) {
        git(&self.store, &["config", "--add", key, value]);
    }

    /// Adds `text` at the end of the repository's configuration, where the
    /// order of sections matters.
    fn append_config(&self, text: &str) {
        let path = self.store.join("config");
        let held = std::fs::read_to_string(&path).unwrap();
        std::fs::write(path, format!("{held}{text}\n")).unwrap();
    }

    /// Makes `url` the remote's.
    fn remote_url(&self, url: &str) {
        git(&self.store, &["config", "remote.origin.url", url]);
    }

    /// A helper that answers `pat` and `pw`, and notes each operation.
    fn noting_helper(&self) -> PathBuf {
        let asked = self.daemon.tmp.path().join("asked");
        self.config(
            "credential.helper",
            &format!(
                "!f() {{ echo $1 >>{}; [ $1 != get ] || {{ echo username=pat; echo password=pw; }}; }}; f",
                asked.display()
            ),
        );
        asked
    }

    /// Files in the repository's pack directory, with their modes.
    fn packs(&self) -> Vec<(String, u32)> {
        fn walk(dir: &Path, under: &str, found: &mut Vec<(String, u32)>) {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let name = format!("{under}{}", entry.file_name().to_string_lossy());
                if entry.file_type().unwrap().is_dir() {
                    walk(&entry.path(), &format!("{name}/"), found);
                } else {
                    let mode = entry.metadata().unwrap().permissions().mode();
                    found.push((name, mode & 0o777));
                }
            }
        }
        let mut found = Vec::new();
        walk(&self.store.join("objects/pack"), "", &mut found);
        found.sort();
        found
    }

    /// How many fetches have a directory of their own beside `objects`.
    fn incoming(&self) -> usize {
        std::fs::read_dir(&self.store)
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("reef-incoming")
            })
            .count()
    }

    /// A commit of `tree` on the served `branch`'s `parents`.
    fn commit(&self, branch: &str, tree: &str, parents: &[&str], message: &str) -> String {
        let mut args = vec!["commit-tree", tree, "-m", message];
        for parent in parents {
            args.extend(["-p", parent]);
        }
        let commit = git(&self.remote, &args);
        git(
            &self.remote,
            &["update-ref", &format!("refs/heads/{branch}"), &commit],
        );
        commit
    }

    fn head(&self, branch: &str) -> String {
        git(&self.remote, &["rev-parse", branch])
    }

    /// A commit on the served `main` with a new file in it; its id.
    fn advance(&self) -> String {
        let blob = git_with(
            &self.remote,
            &["hash-object", "-w", "--stdin"],
            Some("more\n"),
        );
        let tree = git_with(
            &self.remote,
            &["mktree"],
            Some(&format!("100644 blob {blob}\tmore\n")),
        );
        let main = self.head("main");
        self.commit("main", &tree, &[&main], "upstream")
    }

    async fn fetch_all(&self, branches: &[&str]) -> Result<v1::Fetched, ClientError> {
        let response = self
            .daemon
            .client
            .fetch_git_remote(FetchGitRemoteRequest {
                repo: self.repo.clone(),
                git_remote: "origin".to_owned(),
                branches: branches.iter().map(|&b| b.to_owned()).collect(),
                ..FetchGitRemoteRequest::default()
            })
            .await?;
        Ok(response.fetched.unwrap())
    }

    async fn fetch(&self) -> Result<v1::Fetched, ClientError> {
        self.fetch_all(&["main"]).await
    }

    /// jj's fetched refs, as git lists them.
    fn fetched_refs(&self) -> String {
        git(
            &self.store,
            &[
                "for-each-ref",
                "--format=%(refname) %(objectname)",
                "refs/jj/remote-bookmarks",
            ],
        )
    }

    async fn change_id(&self, commit: &str) -> String {
        self.daemon
            .client
            .get_change(GetChangeRequest {
                repo: self.repo.clone(),
                revision: commit.to_owned(),
                ..GetChangeRequest::default()
            })
            .await
            .unwrap()
            .change
            .unwrap()
            .change_id
    }

    /// The reason a fetch of `main` fails with, after which no fetched ref
    /// has moved and nothing of it runs.
    async fn refused(&self) -> (String, std::collections::HashMap<String, String>) {
        let before = self.fetched_refs();
        let error = self.fetch().await.expect_err("the fetch succeeded");
        assert_eq!(self.fetched_refs(), before, "{error:?}");
        let left = processes::left_running(&format!("127.0.0.1:{}", self.server.port()));
        assert!(left.is_empty(), "left running: {left:?}");
        let ClientError::Rpc {
            reason, metadata, ..
        } = error
        else {
            panic!("{error:?}");
        };
        (reason, metadata.into_iter().collect())
    }
}

/// What one engine made of a history with everything a tree can hold.
async fn fetched_history(engine: Engine) -> Vec<String> {
    let fx = Fixture::new(engine).await;
    let base = fx.head("main");
    let blob = |text: &str| git_with(&fx.remote, &["hash-object", "-w", "--stdin"], Some(text));
    let tree = |entries: &str| git_with(&fx.remote, &["mktree", "--missing"], Some(entries));
    let inner = tree(&format!(
        "100755 blob {}\trun\n120000 blob {}\tlink\n100644 blob {}\tempty\n",
        blob("#!/bin/sh\n"),
        blob("run"),
        blob("")
    ));
    let submodule = "160000 commit 1111111111111111111111111111111111111111\tsub\n";
    let first = tree(&format!("040000 tree {inner}\tdir\n{submodule}"));
    let one = fx.commit("main", &first, &[&base], "one");
    let side_tree = tree(&format!("100644 blob {}\tside\n", blob("side\n")));
    let side = fx.commit("topic", &side_tree, &[&base], "side");
    let both = tree(&format!(
        "040000 tree {inner}\tdir\n100644 blob {}\tside\n",
        blob("side\n")
    ));
    let merge = fx.commit("main", &both, &[&one, &side], "merge");
    // A commit that names its change, as jj writes one.
    let headed = git_with(
        &fx.remote,
        &["hash-object", "-t", "commit", "-w", "--stdin"],
        Some(&format!(
            "tree {both}\nparent {merge}\nauthor Robin <robin@example.com> 1700000000 +0000\n\
             committer Robin <robin@example.com> 1700000000 +0000\n\
             change-id zzzzzzzzzzzzzzzzkkkkkkkkkkkkkkkk\n\nnamed\n"
        )),
    );
    git(&fx.remote, &["update-ref", "refs/heads/main", &headed]);

    let mut said = vec![format!(
        "{:?}",
        fx.fetch_all(&["main", "topic", "gone"]).await.unwrap()
    )];
    said.push(fx.fetched_refs());
    for commit in [&one, &side, &merge, &headed] {
        said.push(format!("{commit} is {}", fx.change_id(commit).await));
    }
    // Every object the refs reach is here, and hashes to its name.
    git(&fx.store, &["fsck", "--connectivity-only"]);
    said.push(git(&fx.store, &["rev-list", "--objects", &headed, &side]));
    // Nothing new.
    said.push(format!(
        "{:?}",
        fx.fetch_all(&["main", "topic"]).await.unwrap()
    ));
    // A branch the remote deleted leaves git's fetched refs.
    git(&fx.remote, &["update-ref", "-d", "refs/heads/topic"]);
    said.push(format!("{:?}", fx.fetch_all(&["topic"]).await.unwrap()));
    said.push(fx.fetched_refs());
    // A rewritten branch is taken as it is.
    let rewritten = fx.commit("main", &first, &[&base], "rewritten");
    said.push(format!("{rewritten} {:?}", fx.fetch().await.unwrap()));
    said.push(fx.fetched_refs());
    said
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fetch_works_without_a_git_program() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new(Engine::Own).await;
    let upstream = fx.advance();
    let fetched = fx.fetch().await.unwrap();
    assert_eq!(fetched.branches[0].commit_id, upstream);
    git(&fx.store, &["fsck", "--connectivity-only"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn both_engines_fetch_the_same() {
    if !has_git() {
        return;
    }
    let (git, own) = tokio::join!(fetched_history(Engine::Git), fetched_history(Engine::Own));
    assert_eq!(git.len(), own.len());
    for (git, own) in git.iter().zip(&own) {
        assert_eq!(git, own);
    }
}

/// How the server or the settings break one fetch.
#[derive(Clone, Copy, Debug)]
enum Breaks {
    /// Credentials wanted, and no helper has any.
    NoCredentials,
    /// The helper's are wrong.
    WrongCredentials,
    /// The connection closes before an answer.
    Down,
    /// Nothing listens where the URL points.
    Unreachable,
    /// The server has no such repository.
    NoRepository,
    /// A file the commit holds is not in the pack.
    MissingObject,
    /// The pack is cut short.
    ShortPack,
    /// What is sent as the pack is not one.
    NoPack,
    /// A thin pack's delta is against a file the repository lacks.
    NoBase,
}

#[tokio::test(flavor = "multi_thread")]
async fn both_engines_refuse_a_broken_fetch() {
    if !has_git() {
        return;
    }
    for (breaks, own) in [
        (Breaks::NoCredentials, "GIT_AUTH_FAILED"),
        (Breaks::WrongCredentials, "GIT_AUTH_FAILED"),
        (Breaks::Down, "GIT_FETCH_FAILED"),
        (Breaks::Unreachable, "GIT_UNREACHABLE"),
        (Breaks::NoRepository, "GIT_FETCH_FAILED"),
        (Breaks::MissingObject, "GIT_FETCH_FAILED"),
        (Breaks::ShortPack, "GIT_FETCH_FAILED"),
        (Breaks::NoPack, "GIT_FETCH_FAILED"),
        (Breaks::NoBase, "GIT_FETCH_FAILED"),
    ] {
        for engine in ENGINES {
            let fx = Fixture::new(engine).await;
            fx.advance();
            match breaks {
                Breaks::NoCredentials => fx.server.set(Mode::Basic("never".to_owned())),
                Breaks::WrongCredentials => {
                    fx.server.set(Mode::Basic("never".to_owned()));
                    fx.config(
                        "credential.helper",
                        "!f() { echo username=pat; echo password=no; }; f",
                    );
                }
                Breaks::Down => fx.server.set(Mode::Down),
                Breaks::Unreachable => {
                    let gone = TcpListener::bind("127.0.0.1:0").unwrap();
                    let port = gone.local_addr().unwrap().port();
                    drop(gone);
                    let url = format!("http://127.0.0.1:{port}/remote.git");
                    git(&fx.store, &["config", "remote.origin.url", &url]);
                }
                Breaks::NoRepository => {
                    let url = fx.server.url("nothing.git");
                    git(&fx.store, &["config", "remote.origin.url", &url]);
                }
                Breaks::MissingObject => fx.server.send_pack(pack_without_the_file(&fx)),
                Breaks::ShortPack => {
                    let mut pack = whole_pack(&fx);
                    pack.truncate(pack.len() - 30);
                    fx.server.send_pack(pack);
                }
                Breaks::NoPack => fx.server.send_pack(vec![b'x'; 4096]),
                Breaks::NoBase => fx.server.send_pack(thin_pack(&fx)),
            }
            let reason = fx.refused().await.0;
            if engine == Engine::Own {
                assert_eq!(reason, own, "{breaks:?}");
            }
        }
    }
}

// A pack is named by what it holds, so a server can send one the repository
// already has, with a tip it does not hold.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_fetch_keeps_the_packs_that_were_here() {
    if !has_git() {
        return;
    }
    for engine in ENGINES {
        let fx = Fixture::new(engine).await;
        // git would unpack so small a pack.
        git(&fx.store, &["config", "transfer.unpackLimit", "1"]);
        let first = fx.advance();
        fx.server.send_pack(whole_pack(&fx));
        fx.fetch().await.unwrap();
        let tree = fx.head("main^{tree}");
        fx.commit("main", &tree, &[&first], "later");
        fx.refused().await;
        if engine == Engine::Own {
            git(&fx.store, &["fsck", "--connectivity-only"]);
        }
    }
}

/// A thin pack of `main`'s newest commit, whose file is a delta against the
/// one in its parent, which the repository has never seen.
fn thin_pack(fx: &Fixture) -> Vec<u8> {
    let mut text = "a line of the file\n".repeat(2000);
    for message in ["big", "bigger"] {
        text.push_str("one more\n");
        let blob = git_with(&fx.remote, &["hash-object", "-w", "--stdin"], Some(&text));
        let tree = git_with(
            &fx.remote,
            &["mktree"],
            Some(&format!("100644 blob {blob}\tbig\n")),
        );
        let parent = fx.head("main");
        fx.commit("main", &tree, &[&parent], message);
    }
    pack_of(&fx.remote, &["--thin", "--revs"], "main\n^main~1\n")
}

fn pack_of(remote: &Path, options: &[&str], objects: &str) -> Vec<u8> {
    let mut child = Command::new("git")
        .arg("--git-dir")
        .arg(remote)
        .args(["pack-objects", "--stdout", "--quiet"])
        .args(options)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(objects.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap().stdout
}

fn whole_pack(fx: &Fixture) -> Vec<u8> {
    let main = fx.head("main");
    let tree = fx.head("main^{tree}");
    let blob = fx.head("main:more");
    pack_of(&fx.remote, &[], &format!("{main}\n{tree}\n{blob}\n"))
}

fn pack_without_the_file(fx: &Fixture) -> Vec<u8> {
    let main = fx.head("main");
    let tree = fx.head("main^{tree}");
    pack_of(&fx.remote, &[], &format!("{main}\n{tree}\n"))
}

#[tokio::test(flavor = "multi_thread")]
async fn both_engines_end_at_their_limits() {
    if !has_git() {
        return;
    }
    let setup = Setup {
        config: "[fetch]\ntimeout = \"10s\"\n[git]\nmemory_limit = \"1GiB\"\n".to_owned(),
        ..Setup::default()
    };
    for (mode, expected) in [
        (Mode::HangRead, "FETCH_TIMEOUT"),
        (Mode::EndlessRead, "GIT_MEMORY_LIMIT"),
        (Mode::EndlessSaying, "GIT_MEMORY_LIMIT"),
    ] {
        for engine in ENGINES {
            let fx = Fixture::with(engine, &setup).await;
            fx.advance();
            fx.server.set(mode.clone());
            let reason = fx.refused().await.0;
            if engine == Engine::Own {
                assert_eq!(reason, expected, "{mode:?}");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn credential_helpers_run_as_git_runs_them() {
    if !has_git() {
        return;
    }
    for engine in ENGINES {
        // A shell command, a path, and a name found on `PATH`.
        for helper in [
            "!f() { cat >>{tmp}/asked; echo username=pat; echo password=pw; }; f",
            "{tmp}/tools/helper",
            "test",
        ] {
            let fx = Fixture::new(engine).await;
            let tmp = fx.daemon.tmp.path().display().to_string();
            let body = format!(
                "cat >>{tmp}/asked; echo $1 >>{tmp}/asked\n[ $1 = get ] && echo username=pat && echo password=pw"
            );
            script(&fx.daemon.tmp.path().join("tools/helper"), &body);
            script(
                &fx.daemon.tmp.path().join("tools/git-credential-test"),
                &body,
            );
            fx.config("credential.helper", &helper.replace("{tmp}", &tmp));
            // cGF0OnB3 is `pat:pw`.
            fx.server.set(Mode::Basic("cGF0OnB3".to_owned()));
            let upstream = fx.advance();
            let fetched = fx.fetch().await.unwrap();
            assert_eq!(
                fetched.branches[0].commit_id, upstream,
                "{engine:?} {helper}"
            );
            if engine == Engine::Own {
                let asked = std::fs::read_to_string(fx.daemon.tmp.path().join("asked")).unwrap();
                assert!(
                    asked.contains(&format!("host=127.0.0.1:{}", fx.server.port())),
                    "{helper}: {asked}"
                );
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_credential_stays_out_of_errors_and_logs() {
    if !has_git() {
        return;
    }
    let setup = Setup {
        env: vec![("REEF_LOG".to_owned(), "trace".to_owned())],
        ..Setup::default()
    };
    let mut fx = Fixture::with(Engine::Own, &setup).await;
    let asked = fx.daemon.tmp.path().join("asked");
    // The helper prints the password where an error would pick it up too.
    fx.config(
        "credential.helper",
        &format!(
            "!f() {{ echo $1 >>{}; echo {SECRET} >&2; echo username=pat; echo password={SECRET}; }}; f",
            asked.display()
        ),
    );
    fx.config("http.extraHeader", &format!("X-Token: {SECRET}-header"));
    fx.server.set(Mode::Basic("never".to_owned()));
    fx.advance();
    let error = fx.fetch().await.unwrap_err();
    assert_eq!(fx.refused().await.0, "GIT_AUTH_FAILED");
    assert!(!format!("{error:?}").contains(SECRET), "{error:?}");
    let asked = std::fs::read_to_string(asked).unwrap();
    assert!(
        asked.contains("get\nerase\n"),
        "a refused password is forgotten: {asked}"
    );
    // A server that repeats what it was sent.
    let sent = base64::engine::general_purpose::STANDARD.encode(format!("pat:{SECRET}"));
    let url = fx.server.url("remote.git");
    let url = url.replace("//", &format!("//pat:{SECRET}@"));
    git(&fx.store, &["config", "remote.origin.url", &url]);
    fx.server.set(Mode::Echo);
    let error = fx.fetch().await.unwrap_err();
    let error = format!("{error:?}");
    assert!(error.contains("you sent"), "{error}");
    assert!(!error.contains(SECRET) && !error.contains(&sent), "{error}");
    fx.daemon.stop();
    // The repository's own configuration holds it, and nothing else may.
    let wrote = fx.daemon.wrote(SECRET);
    assert!(wrote.is_empty(), "{wrote:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_setting_reef_cannot_honour_stops_the_fetch() {
    if !has_git() {
        return;
    }
    for (key, value, named) in [
        ("http.proxy", "http://127.0.0.1:1", "http.proxy"),
        (
            "remote.origin.proxy",
            "http://127.0.0.1:1",
            "remote.origin.proxy",
        ),
        ("http.sslCert", "/nowhere", "http.sslCert"),
        ("http.sslVerify", "false", "http.sslVerify"),
        ("http.cookieFile", "/nowhere", "http.cookieFile"),
        ("http.somethingNew", "1", "http.somethingNew"),
        (
            "credential.credentialStore",
            "plaintext",
            "credential.credentialStore",
        ),
        (
            "remote.origin.uploadpack",
            "other-pack",
            "remote.origin.uploadpack",
        ),
        ("transfer.fsckObjects", "true", "transfer.fsckObjects"),
        ("core.sharedRepository", "group", "core.sharedRepository"),
        ("fetch.fsckObjects", "true", "fetch.fsckObjects"),
        (
            "includeIf.hasconfig:remote.*.url:x.path",
            "nothing",
            "includeif",
        ),
    ] {
        let fx = Fixture::new(Engine::Own).await;
        fx.advance();
        fx.config(key, value);
        fx.server.reset_counts();
        let (reason, metadata) = fx.refused().await;
        assert_eq!(reason, "GIT_SETTING_UNSUPPORTED", "{key}");
        let setting = metadata["setting"].to_ascii_lowercase();
        assert!(
            setting.starts_with(&named.to_ascii_lowercase()),
            "{key}: {setting}"
        );
        assert_eq!(fx.server.reads(), 0, "{key}: nothing was sent");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_variable_reef_cannot_honour_stops_the_fetch() {
    if !has_git() {
        return;
    }
    for name in [
        "http_proxy",
        "ALL_PROXY",
        "GIT_SSL_NO_VERIFY",
        "GIT_PROXY_SSL_CERT",
    ] {
        let setup = Setup {
            env: vec![(name.to_owned(), "http://127.0.0.1:1".to_owned())],
            ..Setup::default()
        };
        let fx = Fixture::with(Engine::Own, &setup).await;
        fx.advance();
        fx.server.reset_counts();
        let (reason, metadata) = fx.refused().await;
        assert_eq!(reason, "GIT_SETTING_UNSUPPORTED", "{name}");
        assert_eq!(metadata["setting"], name);
        assert_eq!(fx.server.reads(), 0, "{name}: nothing was sent");
    }
    // Turned off as git turns it off.
    let setup = Setup {
        env: vec![
            ("http_proxy".to_owned(), "http://127.0.0.1:1".to_owned()),
            ("no_proxy".to_owned(), "127.0.0.1".to_owned()),
        ],
        ..Setup::default()
    };
    let fx = Fixture::with(Engine::Own, &setup).await;
    fx.advance();
    fx.fetch().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn both_engines_follow_the_settings_they_honour() {
    if !has_git() {
        return;
    }
    for engine in ENGINES {
        let fx = Fixture::new(engine).await;
        let upstream = fx.advance();
        let url = fx.server.url("remote.git");
        git(
            &fx.store,
            &["config", "remote.origin.url", "short:remote.git"],
        );
        fx.config(
            &format!("url.{}.insteadOf", url.trim_end_matches("remote.git")),
            "short:",
        );
        fx.config("http.extraHeader", "X-Every: one");
        fx.config(
            "http.https://elsewhere.invalid/.extraHeader",
            "X-Other: two",
        );
        fx.config(
            &format!("http.http://127.0.0.1:{}/.extraHeader", fx.server.port()),
            "X-Here: three",
        );
        fx.config("http.userAgent", "git/reef-test");
        fx.server.record();
        let fetched = fx.fetch().await.unwrap();
        assert_eq!(fetched.branches[0].commit_id, upstream, "{engine:?}");
        if engine == Engine::Git {
            continue;
        }
        let seen = fx.server.seen().to_ascii_lowercase();
        for sent in ["x-every: one", "x-here: three", "user-agent: git/reef-test"] {
            assert!(seen.contains(sent), "{engine:?}: {seen}");
        }
        assert!(!seen.contains("x-other"), "{engine:?}: {seen}");
    }
}

/// Answers every request with a redirect to `to`, and keeps what it was sent.
fn redirecting(to: String) -> (u16, Arc<std::sync::Mutex<String>>) {
    redirector(to, false)
}

/// [`redirecting`]; with `challenge`, a request without credentials is
/// refused instead, so only one that carries them is redirected.
fn redirector(to: String, challenge: bool) -> (u16, Arc<std::sync::Mutex<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(std::sync::Mutex::new(String::new()));
    let kept = Arc::clone(&seen);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let head = read_head(&mut stream);
            let target = head
                .split_whitespace()
                .nth(1)
                .unwrap_or_default()
                .to_owned();
            kept.lock().unwrap().push_str(&head);
            let _ = if challenge && !head.to_ascii_lowercase().contains("\r\nauthorization:") {
                write!(
                    stream,
                    "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"t\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
            } else {
                write!(
                    stream,
                    "HTTP/1.1 301 Moved\r\nLocation: {to}{target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
            };
        }
    });
    (port, seen)
}

fn read_head(stream: &mut TcpStream) -> String {
    let mut head = Vec::new();
    let mut byte = [0];
    while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
        head.push(byte[0]);
    }
    String::from_utf8_lossy(&head).into_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_redirect_to_another_host_carries_no_credential() {
    if !has_git() {
        return;
    }
    for engine in ENGINES {
        let fx = Fixture::new(engine).await;
        let upstream = fx.advance();
        // `localhost` is another host than `127.0.0.1` to a client.
        let to = format!("http://localhost:{}", fx.server.port());
        let (port, first) = redirecting(to);
        let url = format!("http://127.0.0.1:{port}/remote.git");
        git(&fx.store, &["config", "remote.origin.url", &url]);
        fx.config(
            "http.extraHeader",
            &format!("Authorization: Bearer {SECRET}"),
        );
        fx.server.record();
        let fetched = fx.fetch().await.unwrap();
        assert_eq!(fetched.branches[0].commit_id, upstream, "{engine:?}");
        // git drops the header on the redirected request, and may send it to
        // the new host again on the ones that follow. Reef's own never does.
        if engine == Engine::Own {
            assert!(first.lock().unwrap().contains(SECRET));
            let seen = fx.server.seen();
            assert!(!seen.contains(SECRET), "{seen}");
        }
    }
}

/// An `ssh` that runs the server's command here, after `before`.
fn fake_ssh(dir: &Path, before: &str) -> PathBuf {
    let exec = Command::new("git")
        .arg("--exec-path")
        .output()
        .unwrap()
        .stdout;
    let exec = String::from_utf8(exec).unwrap();
    let path = dir.join("ssh");
    script(
        &path,
        &format!(
            "echo \"$@\" >>{}\nfor command; do :; done\n{before}\nPATH={}:$PATH; eval \"exec $command\"",
            dir.join("ssh.args").display(),
            exec.trim()
        ),
    );
    path
}

#[tokio::test(flavor = "multi_thread")]
async fn both_engines_fetch_over_ssh() {
    if !has_git() {
        return;
    }
    for engine in ENGINES {
        let fx = Fixture::new(engine).await;
        let upstream = fx.advance();
        let dir = fx.daemon.tmp.path().to_owned();
        let ssh = fake_ssh(&dir, "");
        fx.config("core.sshCommand", ssh.to_str().unwrap());
        let url = format!("ssh://pat@example.invalid:2222{}", fx.remote.display());
        git(&fx.store, &["config", "remote.origin.url", &url]);
        let fetched = fx.fetch().await.unwrap();
        assert_eq!(fetched.branches[0].commit_id, upstream, "{engine:?}");
        git(&fx.store, &["fsck", "--connectivity-only"]);
        if engine == Engine::Own {
            let args = std::fs::read_to_string(dir.join("ssh.args")).unwrap();
            for part in [
                "-o BatchMode=yes",
                "-o SendEnv=GIT_PROTOCOL",
                "-p 2222",
                "pat@example.invalid git-upload-pack '",
            ] {
                assert!(args.contains(part), "{args}");
            }
        }
        // ssh's own refusal.
        fake_ssh(
            &dir,
            "echo 'pat@example.invalid: Permission denied (publickey).' >&2; exit 255",
        );
        fx.advance();
        let reason = fx.refused().await.0;
        if engine == Engine::Own {
            assert_eq!(reason, "GIT_AUTH_FAILED");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_ssh_remote_without_ssh_says_so() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new(Engine::Own).await;
    git(
        &fx.store,
        &[
            "config",
            "remote.origin.url",
            "git@example.invalid:team/repo.git",
        ],
    );
    let (reason, metadata) = fx.refused().await;
    assert_eq!(reason, "SSH_NOT_FOUND");
    assert_eq!(metadata["ssh"], "ssh");
}

#[tokio::test(flavor = "multi_thread")]
async fn what_only_git_does_is_refused() {
    if !has_git() {
        return;
    }
    for needs in ["local_remote", "protocol", "shallow", "partial"] {
        let fx = Fixture::new(Engine::Own).await;
        let upstream = fx.advance();
        match needs {
            "local_remote" => {
                let path = fx.remote.display().to_string();
                git(&fx.store, &["config", "remote.origin.url", &path]);
            }
            "protocol" => {
                git(
                    &fx.store,
                    &["config", "remote.origin.url", "git://example.invalid/r"],
                );
            }
            "shallow" => {
                let head = git(&fx.store, &["rev-parse", "HEAD"]);
                std::fs::write(fx.store.join("shallow"), format!("{head}\n")).unwrap();
            }
            _ => fx.config("remote.origin.promisor", "true"),
        }
        let (reason, metadata) = fx.refused().await;
        assert_eq!(reason, "GIT_REQUIRED", "{needs} {upstream}");
        assert_eq!(metadata["needs"], needs);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_git_the_person_named_is_never_replaced() {
    if !has_git() {
        return;
    }
    let setup = Setup {
        config: "[gc]\ngit_executable = \"/nowhere/git\"\n".to_owned(),
        ..Setup::default()
    };
    let fx = Fixture::with(Engine::Own, &setup).await;
    fx.advance();
    assert_eq!(fx.refused().await.0, "GIT_NOT_FOUND");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_daemon_says_when_git_is_its_own() {
    if !has_git() {
        return;
    }
    for engine in ENGINES {
        let fx = Fixture::new(engine).await;
        let listed = fx
            .daemon
            .client
            .list_repositories_page(v1::ListRepositoriesRequest::default())
            .await
            .unwrap();
        assert_eq!(listed.own_git, engine == Engine::Own);
    }
}

/// A TLS front for `port`, with a certificate of its own; the certificate's
/// PEM and the port.
fn tls_front(port: u16) -> (String, u16) {
    use rustls::pki_types::PrivateKeyDer;
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let certificate = rcgen::CertificateParams::new(vec!["localhost".to_owned()])
        .unwrap()
        .self_signed(&key)
        .unwrap();
    let pem = certificate.pem();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![certificate.der().clone()],
            PrivateKeyDer::try_from(key.serialize_der()).unwrap(),
        )
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let front = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        while let Ok((stream, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(stream).await else {
                    return;
                };
                let mut plain = tokio::net::TcpStream::connect(("127.0.0.1", port))
                    .await
                    .unwrap();
                let _ = tokio::io::copy_bidirectional(&mut tls, &mut plain).await;
            });
        }
    });
    (pem, front)
}

#[tokio::test(flavor = "multi_thread")]
async fn both_engines_fetch_over_https() {
    if !has_git() {
        return;
    }
    for engine in ENGINES {
        let fx = Fixture::new(engine).await;
        let upstream = fx.advance();
        let (pem, port) = tls_front(fx.server.port());
        let url = format!("https://localhost:{port}/remote.git");
        git(&fx.store, &["config", "remote.origin.url", &url]);
        // Nobody signed it.
        let reason = fx.refused().await.0;
        if engine == Engine::Own {
            assert_eq!(reason, "GIT_FETCH_FAILED");
        }
        let ca = fx.daemon.tmp.path().join("ca.pem");
        std::fs::write(&ca, pem).unwrap();
        fx.config("http.sslCAInfo", ca.to_str().unwrap());
        let fetched = fx.fetch().await.unwrap();
        assert_eq!(fetched.branches[0].commit_id, upstream, "{engine:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_private_repository_that_moved_gets_the_password() {
    if !has_git() {
        return;
    }
    for over_tls in [false, true] {
        for engine in ENGINES {
            let fx = Fixture::new(engine).await;
            let upstream = fx.advance();
            // `cGF0OnB3` is `pat:pw`.
            fx.server.set(Mode::Basic("cGF0OnB3".to_owned()));
            // To another host, or to `https` on the same one.
            let (from, to) = if over_tls {
                let (pem, port) = tls_front(fx.server.port());
                let ca = fx.daemon.tmp.path().join("ca.pem");
                std::fs::write(&ca, pem).unwrap();
                fx.config("http.sslCAInfo", ca.to_str().unwrap());
                ("localhost", format!("https://localhost:{port}"))
            } else {
                (
                    "127.0.0.1",
                    format!("http://localhost:{}", fx.server.port()),
                )
            };
            let (port, _) = redirecting(to);
            fx.remote_url(&format!("http://{from}:{port}/remote.git"));
            let asked = fx.noting_helper();
            let fetched = fx.fetch().await;
            let asked = std::fs::read_to_string(asked).unwrap_or_default();
            let fetched = fetched.unwrap_or_else(|error| {
                panic!("{engine:?} over TLS {over_tls}: {error:?}; helper got {asked:?}")
            });
            assert_eq!(fetched.branches[0].commit_id, upstream, "{engine:?}");
            if engine == Engine::Own {
                assert_eq!(asked, "get\nstore\n", "over TLS {over_tls}");
            }
        }
    }
}

// The server that refuses never got the password, so it is not the password
// that was refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_password_that_was_not_sent_is_not_erased() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new(Engine::Own).await;
    fx.advance();
    fx.server.set(Mode::Basic("never".to_owned()));
    let (port, _) = redirector(format!("http://localhost:{}", fx.server.port()), true);
    fx.remote_url(&format!("http://127.0.0.1:{port}/remote.git"));
    let asked = fx.noting_helper();
    assert_eq!(
        fx.fetch().await.map_err(reason).unwrap_err(),
        "GIT_AUTH_FAILED"
    );
    assert_eq!(std::fs::read_to_string(asked).unwrap(), "get\n");
}

fn reason(error: ClientError) -> String {
    let ClientError::Rpc { reason, .. } = error else {
        panic!("{error:?}");
    };
    reason
}

/// A port that closes every connection, and how many came.
fn counting() -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let came = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = Arc::clone(&came);
    std::thread::spawn(move || {
        for _ in listener.incoming() {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    });
    (port, came)
}

// The proxy variables that apply depend on the URL, so a redirect can bring
// one in.
#[tokio::test(flavor = "multi_thread")]
async fn a_redirect_does_not_go_around_a_proxy() {
    if !has_git() {
        return;
    }
    for (variable, over_tls) in [("https_proxy", true), ("http_proxy", false)] {
        for engine in ENGINES {
            let (proxy, came) = counting();
            let mut env = vec![(variable.to_owned(), format!("http://127.0.0.1:{proxy}"))];
            // The remote itself is exempt, and the host it moved to is not.
            env.push(("no_proxy".to_owned(), "127.0.0.1".to_owned()));
            let fx = Fixture::with(
                engine,
                &Setup {
                    env,
                    ..Setup::default()
                },
            )
            .await;
            fx.advance();
            let to = if over_tls {
                let (pem, port) = tls_front(fx.server.port());
                let ca = fx.daemon.tmp.path().join("ca.pem");
                std::fs::write(&ca, pem).unwrap();
                fx.config("http.sslCAInfo", ca.to_str().unwrap());
                format!("https://localhost:{port}")
            } else {
                format!("http://localhost:{}", fx.server.port())
            };
            let (port, _) = redirecting(to);
            fx.remote_url(&format!("http://127.0.0.1:{port}/remote.git"));
            fx.server.reset_counts();
            let fetched = fx.fetch().await;
            if engine == Engine::Own {
                let error = fetched.expect_err("fetched");
                assert_eq!(fx.server.reads(), 0, "{variable}: reached directly");
                let ClientError::Rpc {
                    reason, metadata, ..
                } = error
                else {
                    panic!("{error:?}");
                };
                assert_eq!(reason, "GIT_SETTING_UNSUPPORTED");
                assert_eq!(metadata["setting"], variable);
                assert_eq!(came.load(std::sync::atomic::Ordering::SeqCst), 0);
            }
        }
    }
}

// What is written for the URL a remote moved to counts as what is written for
// its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_redirect_does_not_go_around_a_setting_for_its_url() {
    if !has_git() {
        return;
    }
    for named in ["proxy", "sslCert", "~/.netrc"] {
        let fx = Fixture::new(Engine::Own).await;
        fx.advance();
        let to = format!("http://localhost:{}", fx.server.port());
        match named {
            "~/.netrc" => std::fs::write(
                fx.daemon.tmp.path().join("home/.netrc"),
                "machine localhost login pat password pw\n",
            )
            .unwrap(),
            key => fx.config(&format!("http.{to}.{key}"), "http://127.0.0.1:1"),
        }
        let (port, _) = redirecting(to);
        fx.remote_url(&format!("http://127.0.0.1:{port}/remote.git"));
        fx.server.reset_counts();
        let (reason, metadata) = fx.refused().await;
        assert_eq!(reason, "GIT_SETTING_UNSUPPORTED", "{named}");
        assert!(metadata["setting"].ends_with(named), "{metadata:?}");
        assert_eq!(fx.server.reads(), 0, "{named}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn askpass_stops_only_a_fetch_that_needs_a_password() {
    if !has_git() {
        return;
    }
    for (variable, configured, ssh, named) in [
        (Some("/nowhere/askpass"), None, None, Some("GIT_ASKPASS")),
        (Some(""), None, None, None),
        (None, Some("/nowhere/askpass"), None, Some("core.askPass")),
        (None, Some(""), None, None),
        // An empty variable hides the setting from git too.
        (Some(""), Some("/nowhere/askpass"), None, None),
        // git takes `SSH_ASKPASS` when neither of the others is set.
        (None, None, Some("/nowhere/askpass"), Some("SSH_ASKPASS")),
        (None, None, Some(""), None),
        (None, Some(""), Some("/nowhere/askpass"), None),
        (Some(""), None, Some("/nowhere/askpass"), None),
    ] {
        for engine in ENGINES {
            let env = [("GIT_ASKPASS", variable), ("SSH_ASKPASS", ssh)]
                .into_iter()
                .filter_map(|(name, value)| Some((name.to_owned(), value?.to_owned())))
                .collect();
            let fx = Fixture::with(
                engine,
                &Setup {
                    env,
                    ..Setup::default()
                },
            )
            .await;
            if let Some(value) = configured {
                fx.config("core.askPass", value);
            }
            let upstream = fx.advance();
            let at = format!("{engine:?} {variable:?} {configured:?} {ssh:?}");
            let fetched = fx.fetch().await.unwrap_or_else(|e| panic!("{at}: {e:?}"));
            assert_eq!(fetched.branches[0].commit_id, upstream, "{at}");
            fx.server.set(Mode::Basic("never".to_owned()));
            fx.advance();
            let (reason, metadata) = fx.refused().await;
            if engine == Engine::Git {
                continue;
            }
            match named {
                Some(named) => {
                    assert_eq!(reason, "GIT_SETTING_UNSUPPORTED", "{at}");
                    assert_eq!(
                        metadata["setting"].to_ascii_lowercase(),
                        named.to_ascii_lowercase()
                    );
                }
                None => assert_eq!(reason, "GIT_AUTH_FAILED", "{at}"),
            }
        }
    }
}

// git asks every matching helper in the order the configuration names them,
// and an empty one forgets those before it, scoped or not.
#[tokio::test(flavor = "multi_thread")]
async fn helpers_are_listed_as_git_lists_them() {
    if !has_git() {
        return;
    }
    for reset in [true, false] {
        for engine in ENGINES {
            let fx = Fixture::new(engine).await;
            let upstream = fx.advance();
            fx.server.set(Mode::Basic("cGF0OnB3".to_owned()));
            let asked = fx.daemon.tmp.path().join("asked");
            let asked_path = asked.display();
            let port = fx.server.port();
            let scoped = if reset {
                "echo username=pat; echo password=pw"
            } else {
                ":"
            };
            let general = if reset {
                String::new()
            } else {
                "!f() { echo username=pat; echo password=pw; }; f".to_owned()
            };
            fx.append_config(&format!(
                "[credential \"http://127.0.0.1:{port}\"]\n\
                 \thelper = \"!f() {{ echo $1 >>{asked_path}; {scoped}; }}; f\"\n\
                 [credential]\n\thelper = \"{general}\""
            ));
            let fetched = fx.fetch().await.map_err(reason);
            let asked = std::fs::read_to_string(asked).unwrap_or_default();
            if reset {
                let refused = fetched.expect_err(&format!("{engine:?} fetched"));
                if engine == Engine::Own {
                    assert_eq!(refused, "GIT_AUTH_FAILED");
                    assert_eq!(asked, "", "the helper was turned off");
                }
            } else {
                let fetched = fetched.unwrap_or_else(|e| panic!("{engine:?}: {e}"));
                assert_eq!(fetched.branches[0].commit_id, upstream, "{engine:?}");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_value_git_would_take_stops_a_fetch() {
    if !has_git() {
        return;
    }
    for (global, local) in [
        ("[transfer]\n\tfsckObjects = true\n", "transfer.fsckObjects"),
        ("[transfer]\n\tfsckObjects = true\n", "fetch.fsckObjects"),
    ] {
        let fx = Fixture::new(Engine::Own).await;
        std::fs::write(fx.daemon.tmp.path().join("home/.gitconfig"), global).unwrap();
        fx.config(local, "false");
        let upstream = fx.advance();
        let fetched = fx
            .fetch()
            .await
            .unwrap_or_else(|e| panic!("{local}: {e:?}"));
        assert_eq!(fetched.branches[0].commit_id, upstream);
    }
}

/// The mode git gives a pack and a loose object, as the test's own umask,
/// which the daemon has too, leaves it.
fn read_only() -> u32 {
    let dir = tempfile::tempdir().unwrap();
    let file = std::fs::File::options()
        .write(true)
        .create_new(true)
        .mode(0o444)
        .open(dir.path().join("probe"))
        .unwrap();
    file.metadata().unwrap().permissions().mode() & 0o777
}

#[tokio::test(flavor = "multi_thread")]
async fn packs_are_written_with_the_modes_git_gives_them() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new(Engine::Own).await;
    fx.config("transfer.unpackLimit", "1");
    fx.advance();
    fx.fetch().await.unwrap();
    let written: std::collections::BTreeSet<(String, u32)> = fx
        .packs()
        .into_iter()
        .filter_map(|(name, mode)| {
            let (_, kind) = name.rsplit_once('.')?;
            matches!(kind, "pack" | "idx").then(|| (kind.to_owned(), mode))
        })
        .collect();
    let both = ["idx", "pack"].map(|kind| (kind.to_owned(), read_only()));
    assert_eq!(written, both.into());
}

// A fetch that is ended cannot clean up after itself. It must leave nothing a
// later one would mistake for what it has, or that stays for good.
#[tokio::test(flavor = "multi_thread")]
async fn an_ended_fetch_leaves_no_pack_behind() {
    if !has_git() {
        return;
    }
    let setup = Setup {
        config: "[fetch]\ntimeout = \"10s\"\n".to_owned(),
        ..Setup::default()
    };
    // Ended while the pack is taken, and between taking and checking one that
    // lacks a file.
    for cut in [false, true] {
        for engine in ENGINES {
            let fx = Fixture::with(engine, &setup).await;
            fx.config("transfer.unpackLimit", "1");
            let upstream = fx.advance();
            let mut pack = if cut {
                whole_pack(&fx)
            } else {
                pack_without_the_file(&fx)
            };
            if cut {
                pack.truncate(pack.len() - 30);
            }
            fx.server.send_pack(pack);
            fx.server.set(Mode::StallAfterPack);
            let before = fx.packs();
            let reason = fx.refused().await.0;
            // git leaves `tmp_` files, which `git gc` removes.
            if engine == Engine::Own {
                assert_eq!(reason, "FETCH_TIMEOUT", "cut {cut}");
                assert_eq!(fx.packs(), before, "cut {cut}");
                // Removed once the guard returns, which may be just after
                // the answer.
                let deadline = Instant::now() + Duration::from_secs(10);
                while fx.incoming() > 0 {
                    assert!(Instant::now() < deadline, "cut {cut}: left behind");
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
            fx.server.set(Mode::Serve);
            fx.server.send_pack(whole_pack(&fx));
            let fetched = fx.fetch().await;
            let fetched = fetched.unwrap_or_else(|e| panic!("{engine:?} cut {cut}: {e:?}"));
            assert_eq!(fetched.branches[0].commit_id, upstream, "{engine:?}");
            if engine == Engine::Own {
                git(&fx.store, &["fsck", "--connectivity-only"]);
            }
        }
    }
}

// The history a new commit rests on may be another directory's, named by a
// path relative to `objects`.
#[tokio::test(flavor = "multi_thread")]
async fn a_repository_that_borrows_objects_fetches() {
    if !has_git() {
        return;
    }
    for engine in ENGINES {
        let fx = Fixture::new(engine).await;
        let upstream = fx.advance();
        let lent = fx.daemon.tmp.path().join("lent");
        std::fs::rename(fx.store.join("objects"), &lent).unwrap();
        std::fs::create_dir_all(fx.store.join("objects/info")).unwrap();
        std::fs::write(fx.store.join("objects/info/alternates"), "../../../lent\n").unwrap();
        let fetched = fx.fetch().await;
        let fetched = fetched.unwrap_or_else(|e| panic!("{engine:?}: {e:?}"));
        assert_eq!(fetched.branches[0].commit_id, upstream, "{engine:?}");
        git(&fx.store, &["fsck", "--connectivity-only"]);
    }
}

/// One commit on the served `step<n>` for each of `files`, each on the one
/// before it, from `main`, adding that many files.
fn steps(remote: &Path, files: &[usize]) -> Vec<String> {
    use std::fmt::Write as _;
    let mut stream = String::new();
    let mut from = "refs/heads/main^0".to_owned();
    for (step, &count) in files.iter().enumerate() {
        let _ = write!(
            stream,
            "commit refs/heads/step{step}\ncommitter Robin <robin@example.com> 1700000000 +0000\n\
             data 4\nstep\nfrom {from}\n"
        );
        for file in 0..count {
            let content = format!("{step} {file}\n");
            let _ = write!(
                stream,
                "M 100644 inline s{step}/{file}\ndata {}\n{content}",
                content.len()
            );
        }
        from = format!("refs/heads/step{step}");
    }
    git_with(remote, &["fast-import", "--quiet"], Some(&stream));
    (0..files.len())
        .map(|step| git(remote, &["rev-parse", &format!("step{step}")]))
        .collect()
}

/// The names in the pack directory that end in `.kind`.
fn packed(fx: &Fixture, kind: &str) -> usize {
    fx.packs()
        .iter()
        .filter(|(name, _)| name.ends_with(kind))
        .count()
}

impl Fixture {
    /// The text of `path` in `commit`, as the daemon reads it.
    async fn read(&self, commit: &str, path: &str) -> String {
        let read = self
            .daemon
            .client
            .read_file_to_end(v1::ReadFileRequest {
                repo: self.repo.clone(),
                revision: commit.to_owned(),
                path: path.to_owned(),
                skip_snapshot: true,
                ..Default::default()
            })
            .await
            .unwrap_or_else(|error| panic!("read {path} at {commit}: {error:?}"));
        String::from_utf8(read.content).unwrap()
    }

    /// A workspace, which the daemon snapshots with the store it then has.
    async fn snapshot_a_workspace(&self) {
        let workspace = self
            .daemon
            .client
            .create_workspace(v1::CreateWorkspaceRequest {
                repo: self.repo.clone(),
                owner: "agent".to_owned(),
                ..Default::default()
            })
            .await
            .unwrap()
            .workspace
            .unwrap();
        std::fs::write(Path::new(&workspace.path).join("written"), "written\n").unwrap();
        self.daemon
            .client
            .snapshot_workspace(&self.repo, &workspace.id, "")
            .await
            .unwrap();
    }
}

// Reef's own git code has nothing to collect for it, so what it adds must
// not fill the daemon's object store, which holds 32 packs as it opens.
#[tokio::test(flavor = "multi_thread")]
async fn a_daemon_keeps_reading_after_many_fetches() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new(Engine::Own).await;
    // A workspace opened on the daemon's first store.
    fx.snapshot_a_workspace().await;
    // 3 or so objects each, then over the 100 git keeps as a pack.
    let files: Vec<usize> = (0..140).map(|n| if n < 100 { 1 } else { 120 }).collect();
    let commits = steps(&fx.remote, &files);
    for (step, commit) in commits.iter().enumerate() {
        git(&fx.remote, &["update-ref", "refs/heads/main", commit]);
        let fetched = fx.fetch().await;
        let fetched = fetched.unwrap_or_else(|error| panic!("fetch {}: {error:?}", step + 1));
        assert_eq!(&fetched.branches[0].commit_id, commit);
        let read = fx.read(commit, &format!("s{step}/0")).await;
        assert_eq!(read, format!("{step} 0\n"));
    }
    for (step, commit) in commits.iter().enumerate() {
        let read = fx.read(commit, &format!("s{step}/0")).await;
        assert_eq!(read, format!("{step} 0\n"));
    }
    assert_eq!((packed(&fx, ".pack"), packed(&fx, ".keep")), (40, 0));
    fx.snapshot_a_workspace().await;
    git(&fx.store, &["fsck", "--connectivity-only"]);
}

// The daemon did not add these, and must see past them all the same.
#[tokio::test(flavor = "multi_thread")]
async fn packs_added_by_anyone_do_not_stop_the_daemon() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new(Engine::Own).await;
    fx.snapshot_a_workspace().await;
    let tree = git(&fx.store, &["rev-parse", "HEAD^{tree}"]);
    let mut head = git(&fx.store, &["rev-parse", "HEAD"]);
    for n in 0..40 {
        let message = format!("local {n}");
        head = git(
            &fx.store,
            &["commit-tree", &tree, "-p", &head, "-m", &message],
        );
        git(&fx.store, &["update-ref", "refs/heads/main", &head]);
        // Without `-a`: each takes only what is loose.
        git(&fx.store, &["repack", "--quiet", "-d"]);
    }
    assert_eq!(packed(&fx, ".pack"), 40);
    let upstream = fx.advance();
    let fetched = fx.fetch().await.unwrap();
    assert_eq!(fetched.branches[0].commit_id, upstream);
    fx.change_id(&head).await;
    fx.snapshot_a_workspace().await;
}

const FETCH: &str = "fetch.unpackLimit";
const TRANSFER: &str = "transfer.unpackLimit";

/// The packs a fetch added and the mode of its loose commit, if there is one.
type Written = (usize, Option<u32>);

/// How `engine` wrote a fetch of three objects under `settings`.
async fn written(engine: Engine, settings: &[(&str, &str)]) -> Written {
    let fx = Fixture::new(engine).await;
    for (key, value) in settings {
        fx.config(key, value);
    }
    let upstream = fx.advance();
    let before = packed(&fx, ".pack");
    let fetched = fx.fetch().await.unwrap();
    assert_eq!(fetched.branches[0].commit_id, upstream);
    git(&fx.store, &["fsck", "--connectivity-only"]);
    let loose = fx
        .store
        .join("objects")
        .join(&upstream[..2])
        .join(&upstream[2..]);
    let mode = loose
        .metadata()
        .ok()
        .map(|meta| meta.permissions().mode() & 0o777);
    (packed(&fx, ".pack") - before, mode)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fetch_is_unpacked_where_git_unpacks_it() {
    if !has_git() {
        return;
    }
    // As git writes them.
    let loose = (0, Some(read_only()));
    let packed = (1, None);
    let cases: [(&[(&str, &str)], Written); 9] = [
        (&[], loose),
        (&[(FETCH, "3")], packed),
        (&[(FETCH, "4")], loose),
        (&[(TRANSFER, "1")], packed),
        (&[(FETCH, "1000"), (TRANSFER, "1")], loose),
        (&[(FETCH, "-1"), (TRANSFER, "1")], packed),
        (&[(FETCH, "0")], loose),
        (&[(TRANSFER, "0")], loose),
        (&[(FETCH, "1k")], loose),
    ];
    for (settings, expected) in cases {
        // git's engine fetches, wherever it writes.
        written(Engine::Git, settings).await;
        assert_eq!(
            written(Engine::Own, settings).await,
            expected,
            "{settings:?}"
        );
    }
    for value in ["abc", ""] {
        let fx = Fixture::new(Engine::Own).await;
        fx.config(FETCH, value);
        fx.advance();
        let (reason, metadata) = fx.refused().await;
        assert_eq!(reason, "GIT_FETCH_FAILED", "{value:?}");
        assert!(
            metadata["git_stderr"].contains("bad numeric config value"),
            "{value:?}: {metadata:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_remote_that_hangs_delays_no_other() {
    if !has_git() {
        return;
    }
    let setup = Setup {
        config: "[fetch]\ntimeout = \"20s\"\n".to_owned(),
        ..Setup::default()
    };
    for engine in ENGINES {
        let fx = Fixture::with(engine, &setup).await;
        fx.config("transfer.unpackLimit", "1");
        let upstream = fx.advance();
        // Another server, which stops after it has sent its pack.
        let served = fx.daemon.tmp.path().join("served");
        let slow = SmartHttp::start(&served);
        slow.send_pack(whole_pack(&fx));
        slow.set(Mode::StallAfterPack);
        slow.record();
        git(
            &fx.store,
            &["remote", "add", "slow", &slow.url("remote.git")],
        );
        let stalled = fx.daemon.client.fetch_git_remote(FetchGitRemoteRequest {
            repo: fx.repo.clone(),
            git_remote: "slow".to_owned(),
            branches: vec!["main".to_owned()],
            ..FetchGitRemoteRequest::default()
        });
        let quick = async {
            while !slow.seen().contains("git-upload-pack HTTP") {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            // Past the slow server's answer, so that its pack is being taken.
            tokio::time::sleep(Duration::from_secs(1)).await;
            let started = Instant::now();
            let fetched = fx.fetch().await;
            // The other's pack stays where it is while it runs.
            let held = fx.incoming();
            (fetched, started.elapsed(), held)
        };
        let (stalled, (fetched, took, held)) = tokio::join!(stalled, quick);
        let fetched = fetched.unwrap_or_else(|error| panic!("{engine:?}: {error:?}"));
        assert_eq!(fetched.branches[0].commit_id, upstream, "{engine:?}");
        let stalled = stalled.expect_err("the stalled fetch succeeded");
        if engine == Engine::Own {
            assert!(took < Duration::from_secs(10), "{took:?}");
            assert_eq!(reason(stalled), "FETCH_TIMEOUT");
            assert_eq!(held, 1);
            let deadline = Instant::now() + Duration::from_secs(10);
            while fx.incoming() > 0 {
                assert!(Instant::now() < deadline, "left behind");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }
}

/// The `Authorization` of each request in `heads`, empty when it has none.
fn authorizations(heads: &str) -> Vec<String> {
    heads
        .split("\r\n\r\n")
        .filter(|head| !head.is_empty())
        .map(|head| {
            head.lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("authorization")
                        .then(|| value.trim().to_owned())
                })
                .unwrap_or_default()
        })
        .collect()
}

fn basic(pair: &str) -> String {
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(pair)
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn a_password_in_the_url_is_sent_only_when_asked() {
    if !has_git() {
        return;
    }
    let server_takes = base64::engine::general_purpose::STANDARD.encode("pat:pw");
    for engine in ENGINES {
        // Nobody asks: nobody gets it.
        let fx = Fixture::new(engine).await;
        fx.advance();
        let port = fx.server.port();
        fx.remote_url(&format!("http://pat:pw@127.0.0.1:{port}/remote.git"));
        fx.server.record();
        fx.fetch().await.unwrap();
        let sent = authorizations(&fx.server.seen());
        if engine == Engine::Own {
            assert!(sent.iter().all(String::is_empty), "{sent:?}");
        }

        // Asked: sent from the second request on, with no helper asked, and
        // given to the helpers to keep. Kept across a redirect that leaves
        // the scheme, host and port.
        for (from, to) in [
            ("", None),
            ("/old", Some(String::new())),
            ("/old", Some(format!("http://127.0.0.1:{port}"))),
        ] {
            let at = format!("{engine:?} {to:?}");
            let fx = Fixture::new(engine).await;
            let upstream = fx.advance();
            let port = fx.server.port();
            let to = to.map(|to| to.replace("{port}", &port.to_string()));
            if let Some(to) = &to {
                // `Location` names this server's own port, known only now.
                let to = if to.is_empty() {
                    "/".to_owned()
                } else {
                    format!("http://127.0.0.1:{port}/")
                };
                fx.server.moved("/old/", &to);
            }
            fx.server.set(Mode::Basic(server_takes.clone()));
            fx.remote_url(&format!("http://pat:pw@127.0.0.1:{port}{from}/remote.git"));
            let asked = fx.noting_helper();
            fx.server.record();
            let fetched = fx.fetch().await.unwrap_or_else(|e| panic!("{at}: {e:?}"));
            assert_eq!(fetched.branches[0].commit_id, upstream, "{at}");
            if engine == Engine::Git {
                continue;
            }
            let sent = authorizations(&fx.server.seen());
            assert!(sent[0].is_empty(), "{at}: {sent:?}");
            assert_eq!(sent.last(), Some(&basic("pat:pw")), "{at}");
            let asked = std::fs::read_to_string(asked).unwrap();
            assert!(asked.lines().all(|line| line == "store"), "{at}: {asked:?}");

            // Refused: erased, and no helper is asked for another.
            fx.server.moved("/nowhere/", "/");
            if to.is_some() {
                fx.server.moved("/old/", "/");
            }
            fx.remote_url(&format!("http://pat:bad@127.0.0.1:{port}{from}/remote.git"));
            std::fs::remove_file(fx.daemon.tmp.path().join("asked")).unwrap();
            fx.advance();
            assert_eq!(fx.refused().await.0, "GIT_AUTH_FAILED", "{at}");
            let asked = std::fs::read_to_string(fx.daemon.tmp.path().join("asked")).unwrap();
            assert_eq!(asked, "erase\n", "{at}");
        }

        // Before a redirect to `https` on the same host: where it moved to
        // never gets the password, and Reef's own sends it nowhere.
        let fx = Fixture::new(engine).await;
        fx.advance();
        let (pem, tls) = tls_front(fx.server.port());
        let ca = fx.daemon.tmp.path().join("ca.pem");
        std::fs::write(&ca, pem).unwrap();
        fx.config("http.sslCAInfo", ca.to_str().unwrap());
        let (port, first) = redirecting(format!("https://localhost:{tls}"));
        fx.remote_url(&format!("http://pat:urlpw@localhost:{port}/remote.git"));
        fx.server.record();
        fx.fetch().await.unwrap();
        let moved_to = authorizations(&fx.server.seen());
        assert!(
            !moved_to.contains(&basic("pat:urlpw")),
            "{engine:?}: {moved_to:?}"
        );
        if engine == Engine::Own {
            let before = authorizations(&first.lock().unwrap());
            for sent in before.iter().chain(&moved_to) {
                assert_eq!(sent, "");
            }
        }
    }
}

// A user name in the URL goes with a relative redirect, as git keeps it,
// and not with an absolute one.
#[tokio::test(flavor = "multi_thread")]
async fn a_user_name_follows_a_relative_redirect() {
    if !has_git() {
        return;
    }
    for relative in [true, false] {
        for engine in ENGINES {
            let fx = Fixture::new(engine).await;
            let upstream = fx.advance();
            let port = fx.server.port();
            let to = if relative {
                "/".to_owned()
            } else {
                format!("http://127.0.0.1:{port}/")
            };
            fx.server.moved("/old/", &to);
            fx.server.set(Mode::Basic(
                base64::engine::general_purpose::STANDARD.encode("pat:pw"),
            ));
            fx.remote_url(&format!("http://pat@127.0.0.1:{port}/old/remote.git"));
            let asked = fx.daemon.tmp.path().join("asked");
            fx.config(
                "credential.helper",
                &format!(
                    "!f() {{ [ $1 != get ] || {{ cat >>{}; echo username=pat; echo password=pw; }}; }}; f",
                    asked.display()
                ),
            );
            let fetched = fx.fetch().await;
            let at = format!("{engine:?} relative {relative}");
            let fetched = fetched.unwrap_or_else(|e| panic!("{at}: {e:?}"));
            assert_eq!(fetched.branches[0].commit_id, upstream, "{at}");
            // Some versions of libcurl drop the name on a relative one too.
            if engine == Engine::Own {
                let asked = std::fs::read_to_string(asked).unwrap();
                assert_eq!(
                    asked.lines().any(|line| line == "username=pat"),
                    relative,
                    "{at}: {asked:?}"
                );
            }
        }
    }
}

// git stops where a setting disallows the protocol a redirect leads to;
// `user` disallows it there, because the person did not name that URL.
#[tokio::test(flavor = "multi_thread")]
async fn a_protocol_a_redirect_may_not_use_is_refused() {
    if !has_git() {
        return;
    }
    for (variable, settings) in [
        (None, vec![("protocol.https.allow", "never")]),
        (None, vec![("protocol.https.allow", "user")]),
        (None, vec![("protocol.allow", "user")]),
        (Some("http"), vec![]),
    ] {
        for engine in ENGINES {
            let env = variable
                .map(|value| ("GIT_ALLOW_PROTOCOL".to_owned(), value.to_owned()))
                .into_iter()
                .collect();
            let fx = Fixture::with(
                engine,
                &Setup {
                    env,
                    ..Setup::default()
                },
            )
            .await;
            fx.advance();
            for (key, value) in &settings {
                fx.config(key, value);
            }
            // Only counts who comes: neither engine may.
            let (second, came) = counting();
            let (port, _) = redirecting(format!("https://localhost:{second}"));
            fx.remote_url(&format!("http://localhost:{port}/remote.git"));
            let at = format!("{engine:?} {variable:?} {settings:?}");
            // Not git's words: they are libcurl's, and differ between its
            // versions.
            let (reason, metadata) = fx.refused().await;
            let came = came.load(std::sync::atomic::Ordering::SeqCst);
            assert_eq!(came, 0, "{at}: {metadata:?}");
            if engine == Engine::Own {
                assert_eq!(reason, "GIT_FETCH_FAILED", "{at}: {metadata:?}");
                let said = &metadata["git_stderr"];
                assert!(said.contains("disabled (in redirect)"), "{at}: {said}");
            }
        }
    }
}

// `objects/pack` may be a link to somewhere else.
#[tokio::test(flavor = "multi_thread")]
async fn a_repository_whose_packs_are_elsewhere_fetches() {
    if !has_git() {
        return;
    }
    for engine in ENGINES {
        let fx = Fixture::new(engine).await;
        fx.config("transfer.unpackLimit", "1");
        let elsewhere = fx.daemon.tmp.path().join("disk/packs");
        std::fs::create_dir_all(elsewhere.parent().unwrap()).unwrap();
        std::fs::create_dir_all(fx.store.join("objects/pack")).unwrap();
        std::fs::rename(fx.store.join("objects/pack"), &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, fx.store.join("objects/pack")).unwrap();
        for _ in 0..2 {
            let upstream = fx.advance();
            let fetched = fx.fetch().await;
            let fetched = fetched.unwrap_or_else(|e| panic!("{engine:?}: {e:?}"));
            assert_eq!(fetched.branches[0].commit_id, upstream, "{engine:?}");
        }
        git(&fx.store, &["fsck", "--connectivity-only"]);
    }
}

// Fetches from several remotes run side by side, each adding a pack under the
// others, to a repository whose stores open with little room for more.
#[tokio::test(flavor = "multi_thread")]
async fn large_fetches_at_once_all_arrive() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new(Engine::Own).await;
    fx.config("transfer.unpackLimit", "1");
    let tree = git(&fx.store, &["rev-parse", "HEAD^{tree}"]);
    let mut head = git(&fx.store, &["rev-parse", "HEAD"]);
    for n in 0..30 {
        let message = format!("local {n}");
        head = git(
            &fx.store,
            &["commit-tree", &tree, "-p", &head, "-m", &message],
        );
        git(&fx.store, &["update-ref", "refs/heads/main", &head]);
        git(&fx.store, &["repack", "--quiet", "-d"]);
    }
    let upstream = fx.advance();
    fx.fetch().await.unwrap();
    let served = fx.daemon.tmp.path().join("served");
    let mut remotes = Vec::new();
    for n in 0..8 {
        let name = format!("r{n}");
        let bare = served.join(format!("{name}.git"));
        git(
            &fx.store,
            &[
                "clone",
                "--quiet",
                "--bare",
                fx.remote.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
        );
        let blob = git_with(&bare, &["hash-object", "-w", "--stdin"], Some(&name));
        let tree = git_with(
            &bare,
            &["mktree"],
            Some(&format!("100644 blob {blob}\t{name}\n")),
        );
        let commit = git(&bare, &["commit-tree", &tree, "-p", &upstream, "-m", &name]);
        git(&bare, &["update-ref", "refs/heads/main", &commit]);
        let url = fx.server.url(&format!("{name}.git"));
        git(&fx.store, &["remote", "add", &name, &url]);
        remotes.push((name, commit));
    }
    let fetches = remotes.iter().map(|(name, _)| {
        fx.daemon.client.fetch_git_remote(FetchGitRemoteRequest {
            repo: fx.repo.clone(),
            git_remote: name.clone(),
            branches: vec!["main".to_owned()],
            ..FetchGitRemoteRequest::default()
        })
    });
    let answers = futures::future::join_all(fetches).await;
    for ((name, commit), answer) in remotes.iter().zip(answers) {
        let response = answer.unwrap_or_else(|error| panic!("{name}: {error:?}"));
        let branch = &response.fetched.unwrap().branches[0];
        assert_eq!(
            (&branch.commit_id, branch.missing),
            (commit, false),
            "{name}"
        );
        fx.change_id(commit).await;
    }
    assert_eq!(fx.incoming(), 0);
}

// Another fetch moving a ref can stop the negotiation, which is then made
// again; a ref that names nothing stops every attempt, and must end the fetch.
#[tokio::test(flavor = "multi_thread")]
async fn a_broken_ref_ends_the_fetch() {
    if !has_git() {
        return;
    }
    for engine in ENGINES {
        let fx = Fixture::new(engine).await;
        fx.advance();
        std::fs::create_dir_all(fx.store.join("refs/aaa")).unwrap();
        std::fs::write(
            fx.store.join("refs/aaa/broken"),
            format!("{}\n", "1".repeat(40)),
        )
        .unwrap();
        fx.server.reset_counts();
        let reason = fx.refused().await.0;
        if engine == Engine::Own {
            assert_eq!(reason, "GIT_FETCH_FAILED");
            assert!(fx.server.reads() <= 2, "{}", fx.server.reads());
        }
    }
}

/// A served `main` two commits ahead, `parent` then `child`, each with a file
/// of its own.
fn two_ahead(fx: &Fixture) -> (String, String) {
    (fx.advance(), {
        let blob = git_with(
            &fx.remote,
            &["hash-object", "-w", "--stdin"],
            Some("later\n"),
        );
        let tree = git_with(
            &fx.remote,
            &["mktree"],
            Some(&format!("100644 blob {blob}\tlater\n")),
        );
        let parent = fx.head("main");
        fx.commit("main", &tree, &[&parent], "later")
    })
}

fn loose(store: &Path, id: &str) -> PathBuf {
    store.join("objects").join(&id[..2]).join(&id[2..])
}

/// Puts `objects` of the served repository into the fetching one as a pack.
fn place_pack(fx: &Fixture, objects: &[String]) {
    let pack = pack_of(&fx.remote, &[], &format!("{}\n", objects.join("\n")));
    let mut child = Command::new("git")
        .arg("--git-dir")
        .arg(&fx.store)
        .args(["index-pack", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&pack).unwrap();
    assert!(child.wait().unwrap().success());
}

// A commit can be there without its history: a fetch that was ended, a power
// cut or another tool left it. git fetches what is missing, and so must Reef.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_whose_history_is_missing_is_fetched_again() {
    if !has_git() {
        return;
    }
    // The tip without its parent, loose and in a pack, and without its file.
    for lacks in ["parent", "parent, packed", "file, packed"] {
        for engine in ENGINES {
            let fx = Fixture::new(engine).await;
            // A second remote of the same commits, as a fetch beside one that
            // has written only some of them.
            let served = fx.daemon.tmp.path().join("served/remote.git");
            let other = fx.daemon.tmp.path().join("served/other.git");
            let (parent, child) = two_ahead(&fx);
            let args = ["clone", "--quiet", "--bare", served.to_str().unwrap()];
            git(&fx.store, &[&args[..], &[other.to_str().unwrap()]].concat());
            let url = fx.server.url("other.git");
            git(&fx.store, &["remote", "add", "other", &url]);
            let tree = fx.head(&format!("{child}^{{tree}}"));
            let blob = fx.head(&format!("{child}:later"));
            match lacks {
                "parent" => {
                    // No ref names what this leaves.
                    let from = fx.remote.to_str().unwrap();
                    git(&fx.store, &["fetch", "--quiet", "--no-tags", from, "main"]);
                    std::fs::remove_file(loose(&fx.store, &parent)).unwrap();
                }
                "parent, packed" => place_pack(&fx, &[child.clone(), tree, blob]),
                _ => {
                    let parents = fx.head(&format!("{parent}^{{tree}}"));
                    let file = fx.head(&format!("{parent}:more"));
                    place_pack(&fx, &[child.clone(), tree, blob, parent.clone(), parents]);
                    assert!(!loose(&fx.store, &file).exists());
                }
            }
            let at = format!("{engine:?} lacks the {lacks}");
            for remote in ["origin", "other"] {
                let fetched = fx
                    .daemon
                    .client
                    .fetch_git_remote(FetchGitRemoteRequest {
                        repo: fx.repo.clone(),
                        git_remote: remote.to_owned(),
                        branches: vec!["main".to_owned()],
                        ..FetchGitRemoteRequest::default()
                    })
                    .await;
                let fetched = fetched.unwrap_or_else(|e| panic!("{at}, {remote}: {e:?}"));
                let branch = &fetched.fetched.unwrap().branches[0];
                assert_eq!(branch.commit_id, child, "{at}, {remote}");
            }
            if engine == Engine::Own {
                git(&fx.store, &["fsck", "--connectivity-only"]);
            }
        }
    }
}

// A fetch that cannot write one of its commits, as on a full disk or when it
// is ended there, must leave none that rests on it.
#[tokio::test(flavor = "multi_thread")]
async fn a_fetch_ended_between_two_commits_leaves_the_next_one_working() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new(Engine::Own).await;
    let parent = fx.advance();
    // A child whose id sorts before its parent's, so that the order of ids
    // would write it first.
    let blob = git_with(
        &fx.remote,
        &["hash-object", "-w", "--stdin"],
        Some("later\n"),
    );
    let tree = git_with(
        &fx.remote,
        &["mktree"],
        Some(&format!("100644 blob {blob}\tlater\n")),
    );
    let mut messages = (0..).map(|n| format!("later {n}"));
    let child = loop {
        let message = messages.next().unwrap();
        let child = fx.commit("main", &tree, &[&parent], &message);
        if child[..2] < parent[..2] {
            break child;
        }
    };
    // A file where the parent's directory would be. Nothing else of this
    // fetch or the repository is there.
    let blocked = fx.store.join("objects").join(&parent[..2]);
    assert!(!blocked.exists(), "{parent}");
    std::fs::write(&blocked, "").unwrap();

    assert_eq!(fx.refused().await.0, "GIT_FETCH_FAILED");
    assert!(
        !loose(&fx.store, &child).exists(),
        "a commit without its parent"
    );

    std::fs::remove_file(&blocked).unwrap();
    let fetched = fx.fetch().await.unwrap();
    assert_eq!(fetched.branches[0].commit_id, child);
    git(&fx.store, &["fsck", "--connectivity-only"]);
}

/// A directory on another disk than the test's files: `/dev/shm` on Linux,
/// or what `REEF_TEST_OTHER_DISK` names.
fn other_disk() -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt as _;
    let named = std::env::var_os("REEF_TEST_OTHER_DISK").map(PathBuf::from);
    let found = named.unwrap_or_else(|| PathBuf::from("/dev/shm"));
    let device = |path: &Path| path.metadata().map(|meta| meta.dev()).ok();
    let elsewhere =
        device(&found).is_some_and(|one| Some(one) != device(&reef_daemon::testing::short_tmp()));
    if !elsewhere {
        eprintln!("skipping: no directory on a second disk");
    }
    elsewhere.then_some(found)
}

// `objects/pack` may be a link to another disk, which nothing can be renamed
// across.
#[tokio::test(flavor = "multi_thread")]
async fn a_repository_whose_packs_are_on_another_disk_fetches() {
    if !has_git() {
        return;
    }
    let Some(disk) = other_disk() else {
        return;
    };
    for engine in ENGINES {
        let packs = tempfile::tempdir_in(&disk).unwrap();
        let fx = Fixture::new(engine).await;
        fx.config("transfer.unpackLimit", "1");
        std::fs::remove_dir_all(fx.store.join("objects/pack")).ok();
        std::os::unix::fs::symlink(packs.path(), fx.store.join("objects/pack")).unwrap();
        for _ in 0..2 {
            let upstream = fx.advance();
            let fetched = fx.fetch().await;
            let fetched = fetched.unwrap_or_else(|e| panic!("{engine:?}: {e:?}"));
            assert_eq!(fetched.branches[0].commit_id, upstream, "{engine:?}");
        }
        git(&fx.store, &["fsck", "--connectivity-only"]);
        if engine == Engine::Git {
            continue;
        }
        let kinds = |kind: &str| packed(&fx, kind);
        assert_eq!((kinds(".keep"), fx.incoming()), (0, 0), "{engine:?}");
        assert!(kinds(".pack") > 0, "{engine:?}");
        assert!(
            std::fs::read_dir(packs.path()).unwrap().all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("tmp_")),
            "{engine:?}"
        );
    }
}

// What is fetched is what git would leave: an empty tree and an empty file
// among it, which a lenient reader answers for without a file.
#[tokio::test(flavor = "multi_thread")]
async fn a_fetch_leaves_a_repository_git_finds_whole() {
    if !has_git() {
        return;
    }
    for engine in ENGINES {
        let fx = Fixture::new(engine).await;
        let empty = git_with(&fx.remote, &["mktree"], Some(""));
        let main = fx.head("main");
        let bare = fx.commit("main", &empty, &[&main], "nothing in it");
        let blob = git_with(&fx.remote, &["hash-object", "-w", "--stdin"], Some(""));
        let tree = git_with(
            &fx.remote,
            &["mktree"],
            Some(&format!("100644 blob {blob}\tempty\n")),
        );
        let upstream = fx.commit("main", &tree, &[&bare], "an empty file");
        let fetched = fx.fetch().await;
        let fetched = fetched.unwrap_or_else(|e| panic!("{engine:?}: {e:?}"));
        assert_eq!(fetched.branches[0].commit_id, upstream, "{engine:?}");
        git(&fx.store, &["fsck", "--full"]);
    }
}

// A power cut can leave a file with nothing in it, here before a ref named
// the commit that has it.
#[tokio::test(flavor = "multi_thread")]
async fn an_object_a_power_cut_emptied_is_written_again() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new(Engine::Own).await;
    let (_, child) = two_ahead(&fx);
    let blob = fx.head(&format!("{child}:later"));
    let from = fx.remote.to_str().unwrap();
    git(&fx.store, &["fetch", "--quiet", "--no-tags", from, "main"]);
    let file = loose(&fx.store, &blob);
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::write(&file, "").unwrap();
    let fetched = fx.fetch().await.unwrap();
    assert_eq!(fetched.branches[0].commit_id, child);
    git(&fx.store, &["fsck", "--full"]);
}

/// Every lock file of git's under `dir`.
fn git_locks(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if entry.file_type().unwrap().is_dir() {
            found.extend(git_locks(&path));
        } else if path.extension().is_some_and(|kind| kind == "lock") {
            found.push(path);
        }
    }
    found
}

/// The variable that names the file in which a test says where the next
/// fetch is to stop or wait.
fn stopping() -> Setup {
    Setup {
        env: vec![("REEF_TEST_FETCH_STEP".to_owned(), "{tmp}/step".to_owned())],
        ..Setup::default()
    }
}

impl Fixture {
    /// A fetch brings `upstream`, and a snapshot and a new workspace work.
    async fn works_again(&self, upstream: &str, at: &str) {
        let fetched = self.fetch().await;
        let fetched = fetched.unwrap_or_else(|e| panic!("{at}: {e:?}"));
        assert_eq!(fetched.branches[0].commit_id, upstream, "{at}");
        self.snapshot_a_workspace().await;
        git(&self.store, &["fsck", "--connectivity-only"]);
    }
}

// The process a limit may kill moves no ref, so it holds no lock of git's
// wherever it ends. The last two kills are of the daemon itself, before it
// moves the refs and just after.
#[tokio::test(flavor = "multi_thread")]
async fn a_fetch_killed_at_any_step_leaves_the_repository_working() {
    if !has_git() {
        return;
    }
    // Each step, and whether the fetch keeps its pack.
    for (step, keeps_pack) in [
        ("listed", false),
        ("received", false),
        ("unpacked", false),
        ("kept", true),
        ("admitted", true),
        ("answering", false),
        ("answered", true),
        ("moved", true),
    ] {
        let mut fx = Fixture::with(Engine::Own, &stopping()).await;
        if keeps_pack {
            fx.config("transfer.unpackLimit", "1");
        }
        git(&fx.store, &["pack-refs", "--all"]);
        let upstream = fx.advance();
        let asked = fx.daemon.tmp.path().join("step");
        std::fs::write(&asked, step).unwrap();
        let ended = fx.fetch().await;
        // One that has written its answer has done its part, and the daemon
        // moves the refs.
        assert_eq!(ended.is_ok(), step == "answering", "{step}: {ended:?}");
        assert!(!asked.exists(), "{step}: never reached");
        if matches!(step, "answered" | "moved") {
            fx.daemon.restart().await;
            // The daemon's to remove, and it ended first.
            assert_eq!((packed(&fx, ".keep"), fx.incoming()), (1, 1), "{step}");
        }
        assert_eq!(git_locks(&fx.store), Vec::<PathBuf>::new(), "{step}");
        fx.works_again(&upstream, step).await;
        assert_eq!((packed(&fx, ".keep"), fx.incoming()), (0, 0), "{step}");
    }
}

// git's engine, ended where a server can end it: before it moves a ref. While
// it moves them it holds its own locks, as in any `git fetch`.
#[tokio::test(flavor = "multi_thread")]
async fn a_git_fetch_ended_by_its_limit_leaves_the_repository_working() {
    if !has_git() {
        return;
    }
    let setup = Setup {
        config: "[fetch]\ntimeout = \"10s\"\n".to_owned(),
        ..Setup::default()
    };
    for (mode, cut) in [
        (Mode::HangRead, false),
        (Mode::StallAfterPack, true),
        (Mode::StallAfterPack, false),
    ] {
        let fx = Fixture::with(Engine::Git, &setup).await;
        fx.config("transfer.unpackLimit", "1");
        git(&fx.store, &["pack-refs", "--all"]);
        let upstream = fx.advance();
        let mut pack = whole_pack(&fx);
        if cut {
            pack.truncate(pack.len() - 30);
        }
        fx.server.send_pack(pack);
        fx.server.set(mode.clone());
        let at = format!("{mode:?} cut {cut}");
        assert!(fx.fetch().await.is_err(), "{at}");
        fx.server.set(Mode::Serve);
        fx.server.send_pack(whole_pack(&fx));
        fx.works_again(&upstream, &at).await;
    }
}

// The server waits for the requests it is answering. A fetch goes on after its
// request is gone, and the daemon waits for that too.
#[tokio::test(flavor = "multi_thread")]
async fn a_shutdown_waits_for_a_fetch_to_move_its_refs() {
    if !has_git() {
        return;
    }
    let mut fx = Fixture::with(Engine::Own, &stopping()).await;
    fx.config("transfer.unpackLimit", "1");
    let upstream = fx.advance();
    let asked = fx.daemon.tmp.path().join("step");
    std::fs::write(&asked, "answered 5000").unwrap();
    let held = async {
        let deadline = Instant::now() + Duration::from_secs(60);
        while asked.exists() {
            assert!(Instant::now() < deadline, "never held");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    // Given up, as by a person who presses Ctrl-C.
    tokio::select! {
        ended = fx.fetch() => panic!("not held: {ended:?}"),
        () = held => {}
    }
    assert!(!fx.fetched_refs().contains(&upstream), "moved too soon");
    fx.daemon.stop();
    assert!(fx.fetched_refs().contains(&upstream));
    assert_eq!((packed(&fx, ".keep"), fx.incoming()), (0, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pack_that_cannot_be_moved_in_leaves_no_keep() {
    use std::fmt::Write as _;
    if !has_git() {
        return;
    }
    let fx = Fixture::new(Engine::Own).await;
    fx.config("transfer.unpackLimit", "1");
    fx.advance();
    let pack = whole_pack(&fx);
    let name = pack[pack.len() - 20..]
        .iter()
        .fold("pack-".to_owned(), |mut name, byte| {
            let _ = write!(name, "{byte:02x}");
            name
        });
    // A directory with something in it, where the pack would go.
    let blocked = fx.store.join("objects/pack").join(format!("{name}.pack"));
    std::fs::create_dir_all(blocked.join("full")).unwrap();
    fx.server.send_pack(pack);
    assert_eq!(fx.refused().await.0, "GIT_FETCH_FAILED");
    assert_eq!((packed(&fx, ".keep"), fx.incoming()), (0, 0));
}

// `refs/replace` shows one object in place of another, which says nothing of
// whether the other is stored.
#[tokio::test(flavor = "multi_thread")]
async fn a_replacement_does_not_stand_in_for_an_object_that_is_not_here() {
    if !has_git() {
        return;
    }
    for replaced in ["commit", "file"] {
        let fx = Fixture::new(Engine::Own).await;
        let upstream = fx.advance();
        let (missing, instead) = match replaced {
            "commit" => (upstream.clone(), fx.head("main~1")),
            _ => (fx.head("main:more"), fx.head("main~1:README.md")),
        };
        std::fs::create_dir_all(fx.store.join("refs/replace")).unwrap();
        let name = fx.store.join("refs/replace").join(missing);
        std::fs::write(name, format!("{instead}\n")).unwrap();
        let fetched = fx.fetch().await;
        let fetched = fetched.unwrap_or_else(|e| panic!("{replaced}: {e:?}"));
        assert_eq!(fetched.branches[0].commit_id, upstream, "{replaced}");
        git(&fx.store, &["--no-replace-objects", "fsck", "--full"]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_ssh_remote_asked_for_protocol_v1_is_asked_for_v0() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new(Engine::Own).await;
    let upstream = fx.advance();
    let ssh = fake_ssh(fx.daemon.tmp.path(), "");
    fx.config("core.sshCommand", ssh.to_str().unwrap());
    fx.config("protocol.version", "1");
    fx.remote_url(&format!("ssh://pat@example.invalid{}", fx.remote.display()));
    let fetched = fx.fetch().await.unwrap();
    assert_eq!(fetched.branches[0].commit_id, upstream);
}

/// Runs `command` as a person would type it, with none of the machine's
/// git configuration.
fn typed(command: &str) -> std::process::Output {
    Command::new("sh")
        .args(["-c", command])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("LC_ALL", "C")
        .output()
        .unwrap()
}

/// Runs the commands a hint gives, as it says to.
fn mend_as_told(hint: &str) {
    let commands: Vec<&str> = hint.split('`').skip(1).step_by(2).collect();
    let [remove, refetch, _, forget] = commands[..] else {
        panic!("{hint}");
    };
    assert!(typed(remove).status.success(), "{remove}");
    for _ in 0..10 {
        let fetched = typed(refetch);
        if fetched.status.success() {
            return;
        }
        let said = String::from_utf8_lossy(&fetched.stderr).into_owned();
        let name = said
            .split_once("bad object ")
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .unwrap_or_else(|| panic!("{refetch}: {said}"));
        let forget = forget.replace("<ref>", name);
        assert!(typed(&forget).status.success(), "{forget}");
    }
    panic!("{refetch} still fails");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_hint_mends_a_repository_that_lost_objects() {
    if !has_git() {
        return;
    }
    // What was lost of what the last fetch brought, and whether the remote
    // has since moved on from it or rewritten it.
    for (lost, then) in [
        ("pack emptied", "same"),
        ("pack emptied", "moved"),
        ("pack emptied", "rewritten"),
        ("pack gone", "same"),
        ("pack gone", "moved"),
        ("tree gone", "moved"),
    ] {
        let at = format!("{lost}, {then}");
        let fx = Fixture::new(Engine::Own).await;
        if lost.starts_with("pack") {
            fx.config("transfer.unpackLimit", "1");
        }
        let base = fx.head("main");
        let first = fx.advance();
        let before = fx.packs();
        fx.fetch().await.unwrap();
        let added: Vec<PathBuf> = fx
            .packs()
            .into_iter()
            .filter(|pack| !before.contains(pack))
            .map(|(name, _)| fx.store.join("objects/pack").join(name))
            .collect();
        match lost {
            "pack emptied" => {
                let pack = added
                    .iter()
                    .find(|path| path.extension().is_some_and(|kind| kind == "pack"))
                    .unwrap();
                std::fs::set_permissions(pack, std::fs::Permissions::from_mode(0o644)).unwrap();
                std::fs::write(pack, "").unwrap();
            }
            "pack gone" => {
                for path in &added {
                    std::fs::remove_file(path).unwrap();
                }
            }
            _ => {
                let tree = fx.head(&format!("{first}^{{tree}}"));
                std::fs::remove_file(loose(&fx.store, &tree)).unwrap();
            }
        }
        let upstream = match then {
            "same" => first,
            "moved" => {
                let tree = git(&fx.remote, &["rev-parse", &format!("{base}^{{tree}}")]);
                fx.commit("main", &tree, &[&first], "later")
            }
            _ => {
                let tree = git(&fx.remote, &["rev-parse", &format!("{base}^{{tree}}")]);
                fx.commit("main", &tree, &[&base], "instead")
            }
        };
        let error = fx.fetch().await.expect_err(&at);
        let hint = error.advice().map(|advice| advice.hint).unwrap_or_default();
        assert_eq!(reason(error), "GIT_FETCH_FAILED", "{at}");
        assert!(hint.contains("is gone"), "{at}: {hint}");
        mend_as_told(&hint);
        fx.works_again(&upstream, &at).await;
        git(&fx.store, &["fsck", "--full"]);
    }
}
