//! What a push or fetch reports when the remote misbehaves (R4.14, ADR
//! 0070): a local smart HTTP server cuts, hangs, streams without end or
//! refuses. After each, the outcome, the stored state, and no process left.
//! Each test prints a note and returns when `git` is not on `PATH`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]
#![allow(clippy::print_stderr, reason = "a skip note when git is missing")]

mod processes;
mod smart_http;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use processes::left_running;
use reef_api::v1::{
    self, CreateWorkspaceRequest, EditFilesRequest, FetchGitRemoteRequest, FileEdit, IfNotJj,
    LandChangeRequest, ListOperationsRequest, OperationFilter, OperationKind, PublishChangeRequest,
    PushLandedRequest, PushState, TransitionChangeRequest, create_workspace_request,
    edit_files_request, file_edit,
};
use reef_daemon::client::{Client, ClientError};
use reef_daemon::config::{ByteSize, Config};
use reef_daemon::testing::{SyntheticRepo, TestDaemon, no_automatic_snapshots};
use reef_lib::jj::settings::Identity;
use reef_testing::git::init_repo;
use smart_http::{Mode, SmartHttp};

const NAME: &str = "Pat Example";
const EMAIL: &str = "pat@example.com";
const GUARD: &str = env!("CARGO_BIN_EXE_reef-test-git-guard");

fn has_git() -> bool {
    let found = Command::new("git").arg("--version").output().is_ok();
    if !found {
        eprintln!("skipping: git is not on PATH");
    }
    found
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("--git-dir")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", NAME)
        .env("GIT_AUTHOR_EMAIL", EMAIL)
        .env("GIT_COMMITTER_NAME", NAME)
        .env("GIT_COMMITTER_EMAIL", EMAIL)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn with_identity(config: &mut Config) {
    no_automatic_snapshots(config);
    config.identity = Identity {
        name: NAME.to_owned(),
        email: EMAIL.to_owned(),
    };
    NAME.clone_into(&mut config.file.identity.name);
    config.file.identity.email = Some(EMAIL.to_owned());
}

struct Fixture {
    /// The daemon in this process, held while the test runs; `None` for a
    /// fixture over a spawned one.
    _daemon: Option<TestDaemon>,
    client: Client,
    tmp: PathBuf,
    server: SmartHttp,
    repo: SyntheticRepo,
    /// The bare remote the server serves.
    remote: PathBuf,
    /// The commit `main` holds on the remote.
    base: String,
}

impl Fixture {
    async fn new() -> Fixture {
        Fixture::with(|_| {}).await
    }

    async fn with(configure: impl FnOnce(&mut Config)) -> Fixture {
        let daemon = TestDaemon::start_with(|config| {
            with_identity(config);
            configure(config);
        })
        .await;
        let client = daemon.client.clone();
        let tmp = daemon.tmp.path().to_owned();
        Fixture::over(tmp, client, Some(daemon), &[]).await
    }

    /// A repository under `tmp` holding `files` too, whose `origin` is a
    /// server of its own, registered with `client`'s daemon.
    async fn over(
        tmp: PathBuf,
        client: Client,
        daemon: Option<TestDaemon>,
        files: &[(&str, &str)],
    ) -> Fixture {
        let root = tmp.join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let base = init_repo(&root, &[&[("README.md", "hello\n")], files].concat());
        let served = tmp.join("served");
        let remote = served.join("remote.git");
        std::fs::create_dir_all(&served).unwrap();
        let status = Command::new("git")
            .args(["init", "--bare", "--quiet"])
            .arg(&remote)
            .status()
            .unwrap();
        assert!(status.success());
        git(&remote, &["config", "http.receivepack", "true"]);
        let http = SmartHttp::start(&served);
        let store = root.join(".git");
        let url = http.url("remote.git");
        git(&store, &["remote", "add", "origin", &url]);
        // Nothing of the machine's: no helper that stores, no proxy.
        git(&store, &["config", "credential.helper", ""]);
        git(&store, &["config", "http.proxy", ""]);
        git(&store, &["push", "--quiet", "origin", "main"]);
        git(&remote, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        http.reset_counts();
        let registered = client
            .register_repository(&root, IfNotJj::InitAlongsideGit)
            .await
            .unwrap();
        let repo = SyntheticRepo {
            root: root.canonicalize().unwrap(),
            id: registered.repository.unwrap().id,
        };
        Fixture {
            _daemon: daemon,
            client,
            tmp,
            server: http,
            repo,
            remote,
            base,
        }
    }

    fn client(&self) -> &Client {
        &self.client
    }

    async fn workspace(&self, file: &str) -> v1::Workspace {
        let ws = self
            .client()
            .create_workspace(CreateWorkspaceRequest {
                repo: self.repo.id.clone(),
                owner: "agent@test".to_owned(),
                start: Some(create_workspace_request::Start::NewOn(self.base.clone())),
                ..CreateWorkspaceRequest::default()
            })
            .await
            .unwrap()
            .workspace
            .unwrap();
        write(&ws, file, "one\n");
        ws
    }

    async fn publish(
        &self,
        ws: &v1::Workspace,
        description: &str,
    ) -> Result<v1::PublishChangeResponse, ClientError> {
        self.client()
            .publish_change(PublishChangeRequest {
                workspace: ws.id.clone(),
                revision: "@".to_owned(),
                description: description.to_owned(),
                ..PublishChangeRequest::default()
            })
            .await
    }

    async fn fetch(&self, branch: &str) -> Result<v1::FetchGitRemoteResponse, ClientError> {
        self.client()
            .fetch_git_remote(FetchGitRemoteRequest {
                repo: self.repo.id.clone(),
                git_remote: "origin".to_owned(),
                branches: vec![branch.to_owned()],
                ..FetchGitRemoteRequest::default()
            })
            .await
    }

    /// Waits until the landing destination's row is in `state`.
    async fn push_row(&self, state: PushState) -> v1::DestinationPush {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let pushes = self.client().list_pushes(&self.repo.id).await.unwrap();
            if let Some(push) = pushes.iter().find(|push| push.state() == state) {
                return push.clone();
            }
            assert!(Instant::now() < deadline, "never {state:?}: {pushes:#?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// The remote's branches but `main`: name and commit.
    fn pushed(&self) -> Vec<(String, String)> {
        git(
            &self.remote,
            &[
                "for-each-ref",
                "--format=%(refname:short) %(objectname)",
                "refs/heads",
            ],
        )
        .lines()
        .filter_map(|line| line.split_once(' '))
        .filter(|(name, _)| *name != "main")
        .map(|(name, commit)| (name.to_owned(), commit.to_owned()))
        .collect()
    }

    /// The one branch a publish made, and its commit.
    fn branch(&self) -> (String, String) {
        let mut pushed = self.pushed();
        assert_eq!(pushed.len(), 1, "{pushed:?}");
        pushed.remove(0)
    }

    async fn publishes(&self) -> usize {
        self.client()
            .list_operations_page(ListOperationsRequest {
                repo: self.repo.id.clone(),
                filter: Some(OperationFilter {
                    kinds: vec![OperationKind::Publish.into()],
                    ..OperationFilter::default()
                }),
                ..ListOperationsRequest::default()
            })
            .await
            .unwrap()
            .operations
            .len()
    }

    /// No git, helper or guard of this remote is still running.
    fn assert_nothing_left(&self) {
        let left = left_running(&format!("127.0.0.1:{}", self.server.port()));
        assert!(left.is_empty(), "left running: {left:#?}");
    }

    /// A commit of someone else's on the remote, on top of `main`.
    fn foreign_commit(&self) -> String {
        let tree = git(&self.remote, &["rev-parse", "main^{tree}"]);
        git(
            &self.remote,
            &["commit-tree", &tree, "-p", "main", "-m", "theirs"],
        )
    }
}

fn write(ws: &v1::Workspace, path: &str, contents: &str) {
    let path = Path::new(&ws.path).join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

fn reason(error: &ClientError) -> &str {
    match error {
        ClientError::Rpc { reason, .. } => reason,
        other => panic!("{other:?}"),
    }
}

fn metadata(error: &ClientError) -> BTreeMap<String, String> {
    match error {
        ClientError::Rpc { metadata, .. } => metadata.clone(),
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_report_lost_after_the_update_is_done() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    let ws = fx.workspace("a.txt").await;
    fx.server.set(Mode::CutAfterUpdate);
    fx.publish(&ws, "Add a").await.unwrap();
    fx.branch();
    assert_eq!(fx.publishes().await, 1);
    assert_eq!(fx.server.updates(), 1);
    fx.assert_nothing_left();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_push_cut_before_the_update_is_not_done() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    let ws = fx.workspace("a.txt").await;
    fx.server.set(Mode::CutBeforeUpdate);
    let error = fx.publish(&ws, "Add a").await.unwrap_err();
    assert_eq!(reason(&error), "GIT_PUSH_FAILED", "{error:?}");
    assert_eq!(fx.pushed(), []);
    assert_eq!(fx.publishes().await, 0);
    // Not repeated by itself.
    assert_eq!(fx.server.updates(), 1);
    fx.assert_nothing_left();
    fx.server.set(Mode::Serve);
    fx.publish(&ws, "").await.unwrap();
    fx.branch();
}

/// The amend after a lost answer: the change must not end divergent.
#[tokio::test(flavor = "multi_thread")]
async fn an_amend_after_a_lost_answer_publishes() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    let ws = fx.workspace("a.txt").await;
    fx.server.set(Mode::CutAfterUpdate);
    let first = fx.publish(&ws, "Add a").await;
    fx.server.set(Mode::Serve);
    let (branch, pushed) = fx.branch();
    write(&ws, "a.txt", "two\n");
    fx.fetch(&branch).await.unwrap();
    let second = fx.publish(&ws, "").await.unwrap();
    assert!(first.is_ok(), "{first:?}");
    assert_ne!(fx.branch().1, pushed, "{second:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_lost_and_unreadable_is_unknown_and_recorded_later() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    let ws = fx.workspace("a.txt").await;
    fx.server.set(Mode::CutAfterUpdateThenDown);
    let error = fx.publish(&ws, "Add a").await.unwrap_err();
    assert_eq!(reason(&error), "PUSH_OUTCOME_UNKNOWN", "{error:?}");
    let (branch, pushed) = {
        fx.server.set(Mode::Serve);
        fx.branch()
    };
    assert_eq!(metadata(&error)["commit_id"], pushed);
    assert!(!metadata(&error).contains_key("remote_commit_id"));
    assert_eq!(fx.publishes().await, 0);
    fx.assert_nothing_left();
    // An amend, then the fetch the hint names: the commit is Reef's own.
    write(&ws, "a.txt", "two\n");
    fx.fetch(&branch).await.unwrap();
    assert_eq!(fx.publishes().await, 1);
    fx.publish(&ws, "").await.unwrap();
    assert_ne!(fx.branch().1, pushed);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_publish_records_the_push_an_unknown_one_made() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    let ws = fx.workspace("a.txt").await;
    fx.server.set(Mode::CutAfterUpdateThenDown);
    fx.publish(&ws, "Add a").await.unwrap_err();
    fx.server.set(Mode::Serve);
    let pushed = fx.branch().1;
    write(&ws, "a.txt", "two\n");
    fx.publish(&ws, "").await.unwrap();
    assert_ne!(fx.branch().1, pushed);
    assert_eq!(fx.publishes().await, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_branch_moved_after_a_lost_answer_is_unknown_and_named() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    let ws = fx.workspace("a.txt").await;
    let theirs = fx.foreign_commit();
    fx.server.set(Mode::CutAfterUpdateThenMoved(theirs.clone()));
    let error = fx.publish(&ws, "Add a").await.unwrap_err();
    assert_eq!(reason(&error), "PUSH_OUTCOME_UNKNOWN", "{error:?}");
    assert_eq!(metadata(&error)["remote_commit_id"], theirs);
    assert_eq!(fx.publishes().await, 0);
    fx.assert_nothing_left();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_ref_is_the_remotes_refusal() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    let hook = fx.remote.join("hooks/pre-receive");
    std::fs::write(&hook, "#!/bin/sh\necho no thanks >&2\nexit 1\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let ws = fx.workspace("a.txt").await;
    let error = fx.publish(&ws, "Add a").await.unwrap_err();
    assert_eq!(reason(&error), "REMOTE_REJECTED", "{error:?}");
    assert_eq!(fx.pushed(), []);
    assert_eq!(fx.publishes().await, 0);
    // The report settles it: no read after the one before.
    assert_eq!(fx.server.reads(), 1);
    fx.assert_nothing_left();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hung_push_ends_at_the_timeout_and_frees_the_branch() {
    if !has_git() {
        return;
    }
    let fx = Fixture::with(|config| config.file.publish.timeout = Duration::from_secs(5)).await;
    let ws = fx.workspace("a.txt").await;
    fx.server.set(Mode::HangUpdate);
    let started = Instant::now();
    let error = fx.publish(&ws, "Add a").await.unwrap_err();
    assert_eq!(reason(&error), "PUBLISH_TIMEOUT", "{error:?}");
    assert!(started.elapsed() < Duration::from_secs(40));
    assert_eq!(fx.pushed(), []);
    fx.assert_nothing_left();
    fx.server.set(Mode::Serve);
    fx.publish(&ws, "").await.unwrap();
    fx.branch();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hang_after_the_update_is_done() {
    if !has_git() {
        return;
    }
    let fx = Fixture::with(|config| config.file.publish.timeout = Duration::from_secs(5)).await;
    let ws = fx.workspace("a.txt").await;
    fx.server.set(Mode::HangAfterUpdate);
    fx.publish(&ws, "Add a").await.unwrap();
    fx.branch();
    assert_eq!(fx.publishes().await, 1);
    fx.assert_nothing_left();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hung_read_sends_nothing() {
    if !has_git() {
        return;
    }
    let fx = Fixture::with(|config| config.file.publish.timeout = Duration::from_secs(5)).await;
    let ws = fx.workspace("a.txt").await;
    fx.server.set(Mode::HangRead);
    let error = fx.publish(&ws, "Add a").await.unwrap_err();
    assert_eq!(reason(&error), "PUBLISH_TIMEOUT", "{error:?}");
    assert_eq!(fx.server.updates(), 0);
    fx.assert_nothing_left();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_remote_that_cannot_be_read_gets_no_push() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    let ws = fx.workspace("a.txt").await;
    fx.server.set(Mode::Basic("bm90OnRoaXM=".to_owned()));
    let error = fx.publish(&ws, "Add a").await.unwrap_err();
    assert_eq!(reason(&error), "GIT_AUTH_FAILED", "{error:?}");
    assert_eq!(fx.server.updates(), 0);
    fx.assert_nothing_left();
}

/// A replica that answers the read after the push with the old value makes
/// "not done" wrong; the lease still refuses the repeated push.
#[tokio::test(flavor = "multi_thread")]
async fn a_stale_replica_loses_nothing_for_a_new_or_forced_branch() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    let ws = fx.workspace("a.txt").await;
    let stale = fx.tmp.join("stale");
    let copy = || {
        let _ = std::fs::remove_dir_all(&stale);
        std::fs::create_dir_all(&stale).unwrap();
        let status = Command::new("cp")
            .arg("-R")
            .arg(&fx.remote)
            .arg(&stale)
            .status()
            .unwrap();
        assert!(status.success());
    };

    // A new branch.
    copy();
    fx.server.serve_reads_from(Some(stale.clone()));
    fx.server.set(Mode::CutAfterUpdate);
    let error = fx.publish(&ws, "Add a").await.unwrap_err();
    assert_eq!(reason(&error), "GIT_PUSH_FAILED", "{error:?}");
    let (branch, pushed) = fx.branch();
    fx.server.set(Mode::Serve);
    write(&ws, "a.txt", "two\n");
    let error = fx.publish(&ws, "").await.unwrap_err();
    assert_eq!(reason(&error), "BRANCH_MOVED", "{error:?}");
    assert_eq!(fx.branch().1, pushed);

    // The replica catches up: the earlier push is found and recorded.
    fx.server.serve_reads_from(None);
    fx.publish(&ws, "").await.unwrap();
    let published = fx.branch().1;
    assert_ne!(published, pushed);

    // A forced push over someone else's commit.
    let theirs = fx.foreign_commit();
    git(
        &fx.remote,
        &["update-ref", &format!("refs/heads/{branch}"), &theirs],
    );
    fx.fetch(&branch).await.unwrap();
    copy();
    fx.server.serve_reads_from(Some(stale.clone()));
    fx.server.set(Mode::CutAfterUpdate);
    write(&ws, "a.txt", "three\n");
    let force = PublishChangeRequest {
        workspace: ws.id.clone(),
        revision: "@".to_owned(),
        force: true,
        branch: branch.clone(),
        ..PublishChangeRequest::default()
    };
    let error = fx.client().publish_change(force.clone()).await.unwrap_err();
    assert_eq!(reason(&error), "GIT_PUSH_FAILED", "{error:?}");
    let forced = fx.branch().1;
    assert_ne!(forced, theirs);
    fx.server.set(Mode::Serve);
    write(&ws, "a.txt", "four\n");
    let error = fx.client().publish_change(force).await.unwrap_err();
    assert_eq!(reason(&error), "BRANCH_MOVED", "{error:?}");
    assert_eq!(fx.branch().1, forced);
    fx.assert_nothing_left();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_fetch_is_tried_once_more() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    fx.server.set(Mode::DropReads(1));
    let before = fx.server.reads();
    fx.fetch("main").await.unwrap();
    assert_eq!(fx.server.reads() - before, 2);
    fx.server.set(Mode::DropReads(2));
    let before = fx.server.reads();
    let error = fx.fetch("main").await.unwrap_err();
    assert_eq!(reason(&error), "GIT_FETCH_FAILED", "{error:?}");
    assert_eq!(fx.server.reads() - before, 2);
    fx.assert_nothing_left();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hung_fetch_ends_at_the_timeout() {
    if !has_git() {
        return;
    }
    let fx = Fixture::with(|config| config.file.fetch.timeout = Duration::from_secs(3)).await;
    fx.server.set(Mode::HangRead);
    let error = fx.fetch("main").await.unwrap_err();
    assert_eq!(reason(&error), "FETCH_TIMEOUT", "{error:?}");
    fx.assert_nothing_left();
    fx.server.set(Mode::Serve);
    fx.fetch("main").await.unwrap();
}

/// A guard that is killed cannot end git, so the daemon does, before it reads
/// the branch again.
#[tokio::test(flavor = "multi_thread")]
async fn a_killed_guard_leaves_nothing() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    let ws = fx.workspace("a.txt").await;
    fx.server.set(Mode::HangUpdate);
    let publishing = publish_in_the_background(&fx, &ws);
    fx.server.wait_for_update(1);
    kill_guard(&format!("127.0.0.1:{}", fx.server.port()));
    let error = publishing.await.unwrap().unwrap_err();
    assert_eq!(reason(&error), "GIT_PUSH_FAILED", "{error:?}");
    assert_eq!(fx.pushed(), []);
    assert_eq!(fx.publishes().await, 0);
    fx.assert_nothing_left();
}

/// SIGKILLs the guard over the git whose helper's command line has `needle`:
/// the helper's session leader is git, and git's parent is the guard.
fn kill_guard(needle: &str) {
    let ps = |args: &[&str]| {
        let output = Command::new("ps").args(args).output().unwrap();
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    let listed = ps(&["-A", "-ww", "-o", "pid=,command="]);
    let helper = listed
        .lines()
        .find(|line| line.contains(needle))
        .and_then(|line| line.split_whitespace().next()?.parse().ok())
        .expect("a helper of git's is running");
    let git = nix::unistd::getsid(Some(nix::unistd::Pid::from_raw(helper))).unwrap();
    let guard = ps(&["-o", "ppid=", "-p", &git.to_string()]);
    let guard = nix::unistd::Pid::from_raw(guard.trim().parse().unwrap());
    nix::sys::signal::kill(guard, nix::sys::signal::Signal::SIGKILL).unwrap();
}

/// A remote that never stops sending reaches `[git] memory_limit`.
#[tokio::test(flavor = "multi_thread")]
async fn an_endless_answer_ends_at_the_memory_limit() {
    if !has_git() {
        return;
    }
    let fx = Fixture::with(|config| config.file.git.memory_limit = ByteSize(64 << 20)).await;
    let ws = fx.workspace("a.txt").await;
    fx.server.set(Mode::EndlessUpdate);
    let error = fx.publish(&ws, "Add a").await.unwrap_err();
    assert_eq!(reason(&error), "GIT_MEMORY_LIMIT", "{error:?}");
    assert_eq!(fx.pushed(), []);
    assert_eq!(fx.publishes().await, 0);
    fx.assert_nothing_left();
}

/// A credential helper that needs no terminal answers from git's session of
/// its own; one that asks on the terminal fails at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_credential_helper_works_without_a_terminal_and_cannot_ask_on_one() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    let ws = fx.workspace("a.txt").await;
    let store = fx.repo.root.join(".git");
    let helper = |script: &str| {
        git(&store, &["config", "--unset-all", "credential.helper"]);
        git(&store, &["config", "--add", "credential.helper", ""]);
        git(&store, &["config", "--add", "credential.helper", script]);
    };
    // "u:p", as the server wants it.
    fx.server.set(Mode::Basic("dTpw".to_owned()));
    helper("!f() { read answer < /dev/tty && echo username=u && echo password=$answer; }; f");
    let error = fx.publish(&ws, "Add a").await.unwrap_err();
    assert_eq!(reason(&error), "GIT_AUTH_FAILED", "{error:?}");
    assert_eq!(fx.pushed(), []);
    helper("!f() { test \"$1\" = get && echo username=u && echo password=p; }; f");
    fx.publish(&ws, "").await.unwrap();
    fx.branch();
    fx.assert_nothing_left();
}

/// A landing push goes the same way (R3.17): unknown is said on its row, and
/// the next push records it without sending it again.
#[tokio::test(flavor = "multi_thread")]
async fn a_landing_push_lost_and_unreadable_is_recorded_by_the_next() {
    if !has_git() {
        return;
    }
    let daemon = TestDaemon::start_with(with_identity).await;
    let (tmp, client) = (daemon.tmp.path().to_owned(), daemon.client.clone());
    let policy = "version = 1\n[owners]\nidentities = [\"pat\"]\n[landing]\nchecks = \"proposal\"\npush = \"origin\"\n";
    let fx = Fixture::over(tmp, client, Some(daemon), &[("reef-policy.toml", policy)]).await;
    // No branch checked out at the root, as docs/landing.md advises.
    std::fs::write(fx.repo.root.join(".git/HEAD"), format!("{}\n", fx.base)).unwrap();
    let change = fx
        .client()
        .edit_files(EditFilesRequest {
            repo: fx.repo.id.clone(),
            target: Some(edit_files_request::Target::NewOn(fx.base.clone())),
            edits: vec![FileEdit {
                path: "a.txt".to_owned(),
                action: Some(file_edit::Action::Content(b"one\n".to_vec())),
                executable: None,
            }],
            description: Some("Add a".to_owned()),
            ..EditFilesRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap();
    fx.client()
        .transition_change(TransitionChangeRequest {
            repo: fx.repo.id.clone(),
            revision: change.commit_id.clone(),
            to: v1::LifecycleState::Proposed.into(),
            actor: v1::TransitionActor::Agent.into(),
            ..TransitionChangeRequest::default()
        })
        .await
        .unwrap();
    fx.server.set(Mode::CutAfterUpdateThenDown);
    fx.client()
        .land_change(LandChangeRequest {
            repo: fx.repo.id.clone(),
            revision: change.commit_id.clone(),
            wait_ms: 60_000,
            actor: v1::TransitionActor::Agent.into(),
            ..LandChangeRequest::default()
        })
        .await
        .unwrap();
    let row = fx.push_row(PushState::Retrying).await;
    assert_eq!(row.reason, "PUSH_OUTCOME_UNKNOWN", "{row:#?}");
    assert_eq!(fx.publishes().await, 0);
    fx.assert_nothing_left();

    fx.server.set(Mode::Serve);
    fx.client()
        .push_landed(PushLandedRequest {
            repo: fx.repo.id.clone(),
            destination: "main".to_owned(),
            wait: true,
        })
        .await
        .unwrap();
    fx.push_row(PushState::Pushed).await;
    assert_eq!(fx.publishes().await, 1);
    assert_eq!(fx.server.updates(), 1);
}

/// A `reef-daemon` process of its own, with `reef` beside it as an install
/// has them, so the daemon finds its guard itself.
struct Installed {
    tmp: tempfile::TempDir,
    child: Option<Child>,
}

impl Installed {
    fn new() -> Installed {
        let tmp = tempfile::Builder::new()
            .prefix("reef-")
            .tempdir_in(reef_daemon::testing::short_tmp())
            .unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::copy(env!("CARGO_BIN_EXE_reef-daemon"), bin.join("reef-daemon")).unwrap();
        std::fs::copy(GUARD, bin.join("reef")).unwrap();
        std::fs::write(
            tmp.path().join("config.toml"),
            format!(
                "[identity]\nname = \"{NAME}\"\nemail = \"{EMAIL}\"\n[watcher]\nfallback_interval = \"1h\"\nwatched_fallback_interval = \"1h\"\n"
            ),
        )
        .unwrap();
        Installed { tmp, child: None }
    }

    fn reef(&self) -> PathBuf {
        self.tmp.path().join("bin/reef")
    }

    /// Starts the daemon and connects to it.
    async fn start(&mut self) -> Client {
        let state = self.tmp.path().join("state");
        let socket = self.tmp.path().join("daemon.sock");
        // No `reef` on `PATH`: only the one beside the daemon.
        let child = Command::new(self.tmp.path().join("bin/reef-daemon"))
            .env("REEF_STATE_DIR", &state)
            .env("REEF_SOCKET", &socket)
            .env("REEF_CONFIG", self.tmp.path().join("config.toml"))
            .env("PATH", path_without_reef())
            .env_remove("REEF_LOG")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        self.child = Some(child);
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Ok(client) = Client::connect(&socket).await {
                return client;
            }
            assert!(Instant::now() < deadline, "the daemon did not start");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn signal(&mut self, signal: nix::sys::signal::Signal) {
        let mut child = self.child.take().unwrap();
        let pid = nix::unistd::Pid::from_raw(i32::try_from(child.id()).unwrap());
        nix::sys::signal::kill(pid, signal).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "the daemon did not exit");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Installed {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// `PATH` without any directory that holds a `reef`.
fn path_without_reef() -> std::ffi::OsString {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::join_paths(std::env::split_paths(&path).filter(|dir| !dir.join("reef").exists()))
        .unwrap()
}

/// Starts a publish the server will not answer.
fn publish_in_the_background(
    fx: &Fixture,
    ws: &v1::Workspace,
) -> tokio::task::JoinHandle<Result<v1::PublishChangeResponse, ClientError>> {
    let (client, id) = (fx.client.clone(), ws.id.clone());
    tokio::spawn(async move {
        client
            .publish_change(PublishChangeRequest {
                workspace: id,
                revision: "@".to_owned(),
                description: "Add a".to_owned(),
                ..PublishChangeRequest::default()
            })
            .await
    })
}

/// Starts a publish that will not be answered, and waits until the server
/// holds its commit.
async fn publish_until_applied(fx: &Fixture, ws: &v1::Workspace) {
    fx.server.set(Mode::HangAfterUpdate);
    drop(publish_in_the_background(fx, ws));
    let deadline = Instant::now() + Duration::from_secs(60);
    while fx.pushed().is_empty() {
        assert!(Instant::now() < deadline, "the push never arrived");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_daemon_killed_during_a_push_leaves_nothing_and_records_it_later() {
    if !has_git() {
        return;
    }
    let mut installed = Installed::new();
    let client = installed.start().await;
    let mut fx = Fixture::over(installed.tmp.path().to_owned(), client, None, &[]).await;
    let ws = fx.workspace("a.txt").await;
    publish_until_applied(&fx, &ws).await;
    installed.signal(nix::sys::signal::Signal::SIGKILL);
    fx.assert_nothing_left();

    fx.server.set(Mode::Serve);
    fx.client = installed.start().await;
    let (branch, pushed) = fx.branch();
    assert_eq!(fx.publishes().await, 0);
    write(&ws, "a.txt", "two\n");
    fx.fetch(&branch).await.unwrap();
    assert_eq!(fx.publishes().await, 1);
    fx.publish(&ws, "").await.unwrap();
    assert_ne!(fx.branch().1, pushed);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_daemon_stopped_during_a_hung_push_exits_and_leaves_nothing() {
    if !has_git() {
        return;
    }
    let mut installed = Installed::new();
    let client = installed.start().await;
    let fx = Fixture::over(installed.tmp.path().to_owned(), client, None, &[]).await;
    let ws = fx.workspace("a.txt").await;
    publish_until_applied(&fx, &ws).await;
    installed.signal(nix::sys::signal::Signal::SIGTERM);
    fx.assert_nothing_left();
}

/// An upgrade or a removal changes `reef` under a running daemon.
#[tokio::test(flavor = "multi_thread")]
async fn a_reef_removed_or_replaced_under_the_daemon() {
    if !has_git() {
        return;
    }
    let mut installed = Installed::new();
    let client = installed.start().await;
    let fx = Fixture::over(installed.tmp.path().to_owned(), client, None, &[]).await;
    let ws = fx.workspace("a.txt").await;
    let reef = installed.reef();

    std::fs::remove_file(&reef).unwrap();
    let error = fx.publish(&ws, "Add a").await.unwrap_err();
    assert_eq!(reason(&error), "GIT_GUARD_UNAVAILABLE", "{error:?}");
    let error = fx.fetch("main").await.unwrap_err();
    assert_eq!(reason(&error), "GIT_GUARD_UNAVAILABLE", "{error:?}");

    // A `reef` from before the guard reads git's arguments as its own.
    std::fs::write(&reef, "#!/bin/sh\nexit 2\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&reef, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let error = fx.publish(&ws, "").await.unwrap_err();
    assert_eq!(reason(&error), "GIT_GUARD_UNAVAILABLE", "{error:?}");
    assert_eq!(fx.server.updates(), 0);

    // The new one in its place needs no restart.
    std::fs::remove_file(&reef).unwrap();
    std::fs::copy(GUARD, &reef).unwrap();
    fx.publish(&ws, "").await.unwrap();
    fx.branch();
}
