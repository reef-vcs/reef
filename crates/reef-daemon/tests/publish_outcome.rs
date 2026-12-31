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

use nix::unistd::Pid;
use processes::{left_running, pgrep, running};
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
        Fixture::over(tmp, client, Some(daemon), &[], true).await
    }

    /// A repository under `tmp` holding `files` too, whose `origin` is a
    /// server of its own, registered with `client`'s daemon.
    async fn over(
        tmp: PathBuf,
        client: Client,
        daemon: Option<TestDaemon>,
        files: &[(&str, &str)],
        has_main: bool,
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
        if has_main {
            git(&store, &["push", "--quiet", "origin", "main"]);
        }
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

    /// The remote holds each update in its `pre-receive` hook until the gate
    /// file exists, so the server is still applying a push after the client
    /// has gone.
    fn hold_updates(&self) -> PathBuf {
        let gate = self.tmp.join("gate");
        pre_receive(
            &self.remote,
            &format!(
                "n=0\nwhile [ ! -e '{}' ] && [ $n -lt 1200 ]; do sleep 0.05; n=$((n + 1)); done",
                gate.display()
            ),
        );
        gate
    }

    /// Waits for the server to have applied a publish's push.
    async fn applied(&self) -> (String, String) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while self.pushed().is_empty() {
            assert!(Instant::now() < deadline, "the push never arrived");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        self.branch()
    }

    /// Points `origin` at `path` over an ssh that runs the server's command
    /// here, after `before`: the server's standard error reaches git's as it
    /// is, as over ssh.
    fn over_ssh(&self, path: &Path, before: &str) {
        let ssh = self.tmp.join("ssh");
        script(
            &ssh,
            &format!("for command; do :; done\n{before}\neval \"exec git ${{command#git-}}\""),
        );
        let store = self.repo.root.join(".git");
        for (key, value) in [
            ("core.sshCommand", ssh.to_str().unwrap().to_owned()),
            ("ssh.variant", "simple".to_owned()),
            (
                "remote.origin.url",
                format!("example.invalid:{}", path.display()),
            ),
        ] {
            git(&store, &["config", key, &value]);
        }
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

fn open(gate: &Path) {
    std::fs::write(gate, "").unwrap();
}

fn script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn pre_receive(repo: &Path, body: &str) {
    script(&repo.join("hooks/pre-receive"), body);
}

/// Runs `body` in `repo`'s hook when a ref update is `state`: its standard
/// error is not marked as the remote's.
fn reference_transaction(repo: &Path, state: &str, body: &str) {
    script(
        &repo.join("hooks/reference-transaction"),
        &format!("[ \"$1\" = {state} ] || exit 0\n{body}"),
    );
}

fn hint(error: &ClientError) -> String {
    match error {
        ClientError::Rpc { status, .. } => reef_api::error::detail(status).unwrap().hint,
        other => panic!("{other:?}"),
    }
}

/// The branch is where it was and nobody can say it stays there.
fn assert_unsettled(error: &ClientError) {
    let hint = hint(error);
    assert!(hint.contains("may still be applying"), "{hint}");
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
async fn a_push_cut_before_the_update_is_unknown() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    let ws = fx.workspace("a.txt").await;
    fx.server.set(Mode::CutBeforeUpdate);
    let error = fx.publish(&ws, "Add a").await.unwrap_err();
    assert_eq!(reason(&error), "PUSH_OUTCOME_UNKNOWN", "{error:?}");
    assert_unsettled(&error);
    // A branch that is not there is left out, not named in a commit's place.
    assert!(
        !metadata(&error).contains_key("remote_commit_id"),
        "{error:?}"
    );
    assert_eq!(fx.pushed(), []);
    assert_eq!(fx.publishes().await, 0);
    // Not repeated by itself.
    assert_eq!(fx.server.updates(), 1);
    fx.assert_nothing_left();
    fx.server.set(Mode::Serve);
    fx.publish(&ws, "").await.unwrap();
    fx.branch();
}

/// The client is gone and the server goes on: the branch moves after git
/// ended, whatever ended it.
#[tokio::test(flavor = "multi_thread")]
async fn a_push_the_server_is_still_applying_at_the_timeout_is_unknown() {
    if !has_git() {
        return;
    }
    let fx = Fixture::with(|config| config.file.publish.timeout = Duration::from_secs(5)).await;
    let ws = fx.workspace("a.txt").await;
    let gate = fx.hold_updates();
    let error = fx.publish(&ws, "Add a").await.unwrap_err();
    assert_eq!(reason(&error), "PUBLISH_TIMEOUT", "{error:?}");
    assert_unsettled(&error);
    assert_eq!(fx.pushed(), []);
    fx.assert_nothing_left();
    let commit = metadata(&error)["commit_id"].clone();
    open(&gate);
    let (branch, pushed) = fx.applied().await;
    assert_eq!(pushed, commit);
    // The next fetch finds the commit.
    write(&ws, "a.txt", "two\n");
    fx.fetch(&branch).await.unwrap();
    assert_eq!(fx.publishes().await, 1);
    fx.publish(&ws, "").await.unwrap();
    assert_ne!(fx.branch().1, pushed);
}

/// git ends by itself, as at its low-speed limit, while the server goes on:
/// the next publish finds the commit.
#[tokio::test(flavor = "multi_thread")]
async fn a_push_git_gave_up_on_is_unknown_and_the_next_publish_records_it() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    let ws = fx.workspace("a.txt").await;
    let gate = fx.hold_updates();
    fx.server.set(Mode::CutThenApply);
    let error = fx.publish(&ws, "Add a").await.unwrap_err();
    assert_eq!(reason(&error), "PUSH_OUTCOME_UNKNOWN", "{error:?}");
    assert_unsettled(&error);
    assert_eq!(fx.pushed(), []);
    open(&gate);
    let pushed = fx.applied().await.1;
    fx.server.set(Mode::Serve);
    write(&ws, "a.txt", "two\n");
    fx.publish(&ws, "").await.unwrap();
    assert_ne!(fx.branch().1, pushed);
    assert_eq!(fx.publishes().await, 2);
}

/// A report with no line for the branch is no word on it.
#[tokio::test(flavor = "multi_thread")]
async fn a_report_without_the_ref_is_unknown() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    let ws = fx.workspace("a.txt").await;
    fx.server.set(Mode::ReportWithoutTheRef);
    let error = fx.publish(&ws, "Add a").await.unwrap_err();
    assert_eq!(reason(&error), "PUSH_OUTCOME_UNKNOWN", "{error:?}");
    fx.assert_nothing_left();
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
    pre_receive(&fx.remote, "echo no thanks >&2\nexit 1");
    let ws = fx.workspace("a.txt").await;
    let error = fx.publish(&ws, "Add a").await.unwrap_err();
    assert_eq!(reason(&error), "REMOTE_REJECTED", "{error:?}");
    assert_eq!(fx.pushed(), []);
    assert_eq!(fx.publishes().await, 0);
    fx.assert_nothing_left();
    // Read once, and the branch is not there. The push is kept, so the next
    // publish reads once more before it pushes.
    assert_eq!(fx.server.reads(), 1);
    std::fs::remove_file(fx.remote.join("hooks/pre-receive")).unwrap();
    fx.server.reset_counts();
    fx.publish(&ws, "").await.unwrap();
    assert_eq!(fx.server.reads(), 1);
}

/// One URL's refusal says nothing of what the other did.
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_by_one_of_two_push_urls_is_unknown() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    let other = fx.tmp.join("served/other.git");
    let status = Command::new("git")
        .args(["init", "--bare", "--quiet"])
        .arg(&other)
        .status()
        .unwrap();
    assert!(status.success());
    git(&other, &["config", "http.receivepack", "true"]);
    let store = fx.repo.root.join(".git");
    for name in ["remote.git", "other.git"] {
        let url = fx.server.url(name);
        git(
            &store,
            &["remote", "set-url", "--add", "--push", "origin", &url],
        );
    }
    for (refusing, taking, file) in [(&fx.remote, &other, "a.txt"), (&other, &fx.remote, "b.txt")] {
        pre_receive(refusing, "exit 1");
        let ws = fx.workspace(file).await;
        let error = fx.publish(&ws, "Add one").await.unwrap_err();
        assert_eq!(reason(&error), "PUSH_OUTCOME_UNKNOWN", "{error:?}");
        let branch = format!("refs/heads/{}", branch_of(&ws));
        assert_eq!(
            git(taking, &["rev-parse", &branch]),
            metadata(&error)["commit_id"]
        );
        std::fs::remove_file(refusing.join("hooks/pre-receive")).unwrap();
    }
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
    assert_unsettled(&error);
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

/// No read goes before a push: a hung one holds up nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_publish_asks_nothing_of_the_remote_but_the_push() {
    if !has_git() {
        return;
    }
    let fx = Fixture::with(|config| config.file.publish.timeout = Duration::from_secs(10)).await;
    let ws = fx.workspace("a.txt").await;
    fx.server.set(Mode::HangRead);
    fx.publish(&ws, "Add a").await.unwrap();
    fx.branch();
    assert_eq!(fx.server.reads(), 0);
    fx.assert_nothing_left();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_push_url_that_cannot_be_read_publishes() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    git(&fx.remote, &["config", "http.uploadpack", "false"]);
    let ws = fx.workspace("a.txt").await;
    fx.publish(&ws, "Add a").await.unwrap();
    fx.branch();
    assert_eq!(fx.publishes().await, 1);
    fx.assert_nothing_left();
}

/// With an earlier push open the branch is read first; a read that fails
/// stops nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_that_fails_never_stops_the_push() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    git(&fx.remote, &["config", "http.uploadpack", "false"]);
    let ws = fx.workspace("a.txt").await;
    fx.server.set(Mode::CutAfterUpdate);
    let error = fx.publish(&ws, "Add a").await.unwrap_err();
    assert_eq!(reason(&error), "PUSH_OUTCOME_UNKNOWN", "{error:?}");
    assert!(!metadata(&error).contains_key("remote_commit_id"));
    fx.server.set(Mode::Serve);
    // git finds the branch up to date, so the publish is recorded.
    fx.publish(&ws, "").await.unwrap();
    assert_eq!(fx.publishes().await, 1);
    fx.assert_nothing_left();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_push_that_never_got_in_is_not_done() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    let ws = fx.workspace("a.txt").await;
    fx.server.set(Mode::Basic("bm90OnRoaXM=".to_owned()));
    let error = fx.publish(&ws, "Add a").await.unwrap_err();
    assert_eq!(reason(&error), "GIT_AUTH_FAILED", "{error:?}");
    fx.server.set(Mode::Down);
    let error = fx.publish(&ws, "").await.unwrap_err();
    assert_eq!(reason(&error), "GIT_PUSH_FAILED", "{error:?}");
    // Nothing listens on port 1.
    let store = fx.repo.root.join(".git");
    git(
        &store,
        &[
            "config",
            "remote.origin.pushurl",
            "http://127.0.0.1:1/x.git",
        ],
    );
    let error = fx.publish(&ws, "").await.unwrap_err();
    assert_eq!(reason(&error), "GIT_UNREACHABLE", "{error:?}");
    assert_eq!(fx.server.updates(), 0);
    // Nothing to look for, so the next publish reads nothing.
    git(&store, &["config", "--unset", "remote.origin.pushurl"]);
    fx.server.set(Mode::Serve);
    fx.publish(&ws, "").await.unwrap();
    assert_eq!(fx.server.reads(), 0);
    fx.assert_nothing_left();
}

/// A fetch does not wait for a publish of the branch it reads: that one
/// records itself.
#[tokio::test(flavor = "multi_thread")]
async fn a_fetch_never_waits_for_a_running_publish() {
    if !has_git() {
        return;
    }
    let fx = Fixture::with(|config| config.file.fetch.timeout = Duration::from_secs(10)).await;
    let ws = fx.workspace("a.txt").await;
    let branch = branch_of(&ws);
    let gate = fx.hold_updates();
    let publishing = publish_in_the_background(&fx, &ws);
    fx.server.wait_for_update(1);
    let started = Instant::now();
    fx.fetch(&branch).await.unwrap();
    fx.fetch("main").await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(10));
    open(&gate);
    publishing.await.unwrap().unwrap();
    assert_eq!(fx.branch().0, branch);
    assert_eq!(fx.publishes().await, 1);
}

/// A replica that answers a read with the old value: the push is unknown, and
/// the lease refuses the next one until the replica has caught up.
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
    assert_eq!(reason(&error), "PUSH_OUTCOME_UNKNOWN", "{error:?}");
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
    assert_eq!(reason(&error), "PUSH_OUTCOME_UNKNOWN", "{error:?}");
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

/// A guard that is killed cannot end git, so the daemon does. The server has
/// the push by then, and goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_killed_guard_leaves_nothing() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    let ws = fx.workspace("a.txt").await;
    let gate = fx.hold_updates();
    let publishing = publish_in_the_background(&fx, &ws);
    fx.server.wait_for_update(1);
    kill_guard(&format!("127.0.0.1:{}", fx.server.port()));
    let error = publishing.await.unwrap().unwrap_err();
    assert_eq!(reason(&error), "PUSH_OUTCOME_UNKNOWN", "{error:?}");
    assert_unsettled(&error);
    assert_eq!(fx.pushed(), []);
    assert_eq!(fx.publishes().await, 0);
    fx.assert_nothing_left();
    open(&gate);
    let (branch, _) = fx.applied().await;
    fx.fetch(&branch).await.unwrap();
    assert_eq!(fx.publishes().await, 1);
}

/// The branch a publish of `ws` goes to: `reef/` and its change id as jj
/// writes it, with `z` for 0 down to `k` for f.
fn branch_of(ws: &v1::Workspace) -> String {
    let letters = ws.change_id[..12]
        .chars()
        .map(|digit| char::from(b"zyxwvutsrqponmlk"[digit.to_digit(16).unwrap() as usize]));
    format!("reef/{}", letters.collect::<String>())
}

/// SIGKILLs the guard over the git whose helper's command line has `needle`:
/// the helper's session leader is git, and git's parent is the guard.
fn kill_guard(needle: &str) {
    let helper = *running(needle)
        .first()
        .expect("a helper of git's is running");
    let git = nix::unistd::getsid(Some(Pid::from_raw(helper))).unwrap();
    // Whichever `reef` the daemon runs as its guard.
    let guard = pgrep(&["-f", "--", "reef"])
        .into_iter()
        .find(|guard| pgrep(&["-P", &guard.to_string()]).contains(&git.as_raw()))
        .expect("git's guard is running");
    nix::sys::signal::kill(Pid::from_raw(guard), nix::sys::signal::Signal::SIGKILL).unwrap();
}

/// A remote that never stops sending reaches the bound on what git writes.
#[tokio::test(flavor = "multi_thread")]
async fn an_endless_answer_ends_at_the_output_bound() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    let ws = fx.workspace("a.txt").await;
    fx.server.set(Mode::EndlessUpdate);
    let error = fx.publish(&ws, "Add a").await.unwrap_err();
    assert_eq!(reason(&error), "GIT_MEMORY_LIMIT", "{error:?}");
    assert_eq!(metadata(&error)["output_limit"], "64MiB");
    assert_unsettled(&error);
    assert_eq!(fx.pushed(), []);
    assert_eq!(fx.publishes().await, 0);
    fx.assert_nothing_left();
}

/// The memory limit passed while the server applies the push. A credential
/// helper's background job stands in for a git that grows.
#[tokio::test(flavor = "multi_thread")]
async fn a_push_ended_at_the_memory_limit_is_unknown() {
    if !has_git() {
        return;
    }
    let fx = Fixture::with(|config| config.file.git.memory_limit = ByteSize(100 << 20)).await;
    let ws = fx.workspace("a.txt").await;
    let grow = fx.tmp.join("grow");
    let store = fx.repo.root.join(".git");
    git(
        &store,
        &[
            "config",
            "--add",
            "credential.helper",
            &format!(
                "!f() {{ test \"$1\" = get || return 0; (while [ ! -e '{}' ]; do sleep 0.05; done; (head -c 300000000 /dev/zero; sleep 60) | tail) >/dev/null 2>&1 & echo username=u; echo password=p; }}; f",
                grow.display()
            ),
        ],
    );
    fx.server.set(Mode::Basic("dTpw".to_owned()));
    let gate = fx.hold_updates();
    let publishing = publish_in_the_background(&fx, &ws);
    fx.server.wait_for_update(1);
    open(&grow);
    let error = publishing.await.unwrap().unwrap_err();
    assert_eq!(reason(&error), "GIT_MEMORY_LIMIT", "{error:?}");
    assert_eq!(metadata(&error)["memory_limit"], "100MiB");
    assert!(
        hint(&error).contains("pack.windowMemory"),
        "{}",
        hint(&error)
    );
    assert_unsettled(&error);
    fx.assert_nothing_left();
    open(&gate);
    let (branch, _) = fx.applied().await;
    fx.fetch(&branch).await.unwrap();
    assert_eq!(fx.publishes().await, 1);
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
    let fx = landing_fixture().await;
    fx.server.set(Mode::CutAfterUpdateThenDown);
    land(&fx, "a.txt", &fx.base).await;
    let row = fx.push_row(PushState::Retrying).await;
    assert_eq!(row.reason, "PUSH_OUTCOME_UNKNOWN", "{row:#?}");
    assert!(row.hint.contains("tries again by itself"), "{row:#?}");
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

/// The destination has moved on by the next push: its lease fails, and the
/// fetch that follows records the earlier one.
#[tokio::test(flavor = "multi_thread")]
async fn a_landing_after_an_unknown_push_records_both() {
    if !has_git() {
        return;
    }
    let fx = landing_fixture().await;
    fx.server.set(Mode::CutAfterUpdateThenDown);
    let first = land(&fx, "a.txt", &fx.base).await;
    fx.push_row(PushState::Retrying).await;
    fx.server.set(Mode::Serve);
    land(&fx, "b.txt", &first).await;
    fx.push_row(PushState::Pushed).await;
    assert_eq!(fx.publishes().await, 2);
    fx.assert_nothing_left();
}

/// A server that keeps its connection open and drops it once it has applied a
/// push: curl sends the push again, and the remote refuses that copy.
#[tokio::test(flavor = "multi_thread")]
async fn a_push_curl_sent_again_is_done() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    fx.server.keep_alive();
    let ws = fx.workspace("a.txt").await;
    // A new branch, then an amend of the published change.
    for (round, description) in [(1, "Add a"), (2, "")] {
        write(&ws, "a.txt", &format!("{round}\n"));
        fx.server.set(Mode::LoseOneAnswer);
        fx.publish(&ws, description).await.unwrap();
        assert_eq!(fx.server.updates(), 2 * round, "not sent again");
        assert_eq!(fx.publishes().await, round as usize);
    }
    write(&ws, "a.txt", "3\n");
    fx.publish(&ws, "").await.unwrap();
    assert_eq!(fx.publishes().await, 3);
    fx.assert_nothing_left();
}

/// The same with a branch that cannot be read: the push is kept, so that the
/// next publish records it.
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_the_branch_cannot_be_checked_after_keeps_the_push() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    fx.server.keep_alive();
    let ws = fx.workspace("a.txt").await;
    for (round, description) in [(1, "Add a"), (2, "")] {
        write(&ws, "a.txt", &format!("{round}\n"));
        git(&fx.remote, &["config", "http.uploadpack", "false"]);
        fx.server.set(Mode::LoseOneAnswer);
        let error = fx.publish(&ws, description).await.unwrap_err();
        assert_eq!(reason(&error), "REMOTE_REJECTED", "{error:?}");
        let hint = hint(&error);
        assert!(hint.contains("could not check"), "{hint}");
        git(&fx.remote, &["config", "http.uploadpack", "true"]);
        write(&ws, "a.txt", &format!("{round} amended\n"));
        fx.publish(&ws, "").await.unwrap();
    }
    assert_eq!(fx.publishes().await, 4);
    fx.assert_nothing_left();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_after_a_refusal_has_its_own_limit() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    pre_receive(&fx.remote, "exit 1");
    fx.server.set(Mode::HangRead);
    let ws = fx.workspace("a.txt").await;
    let started = Instant::now();
    let error = fx.publish(&ws, "Add a").await.unwrap_err();
    assert_eq!(reason(&error), "REMOTE_REJECTED", "{error:?}");
    let hint = hint(&error);
    assert!(hint.contains("could not check"), "{hint}");
    assert!(started.elapsed() < Duration::from_secs(40));
    fx.assert_nothing_left();
}

/// git refuses on a stale value for a commit an earlier push may have put
/// there: the branch is read once.
#[tokio::test(flavor = "multi_thread")]
async fn stale_info_after_an_open_push_reads_the_branch() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    let ws = fx.workspace("a.txt").await;
    fx.server.set(Mode::CutAfterUpdateThenDown);
    let error = fx.publish(&ws, "Add a").await.unwrap_err();
    assert_eq!(reason(&error), "PUSH_OUTCOME_UNKNOWN", "{error:?}");
    let (branch, _) = fx.branch();
    // A replica that still has the pushed commit, while the branch the push
    // sees holds someone else's.
    let replica = fx.tmp.join("replica");
    std::fs::create_dir_all(&replica).unwrap();
    let status = Command::new("cp")
        .arg("-R")
        .arg(&fx.remote)
        .arg(&replica)
        .status()
        .unwrap();
    assert!(status.success());
    let theirs = fx.foreign_commit();
    git(
        &fx.remote,
        &["update-ref", &format!("refs/heads/{branch}"), &theirs],
    );
    // Each time the read before the push is dropped.
    fx.server.set(Mode::DropReads(1));
    let error = fx.publish(&ws, "").await.unwrap_err();
    assert_eq!(reason(&error), "BRANCH_MOVED", "{error:?}");
    assert!(!hint(&error).contains("could not check"), "{error:?}");
    fx.server.set(Mode::DropReads(2));
    let error = fx.publish(&ws, "").await.unwrap_err();
    assert_eq!(reason(&error), "BRANCH_MOVED", "{error:?}");
    assert!(hint(&error).contains("could not check"), "{error:?}");
    assert_eq!(fx.publishes().await, 0);
    fx.server.serve_reads_from(Some(replica));
    fx.server.set(Mode::DropReads(1));
    fx.publish(&ws, "").await.unwrap();
    assert_eq!(fx.publishes().await, 1);
    fx.assert_nothing_left();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_landing_push_curl_sent_again_is_done() {
    if !has_git() {
        return;
    }
    // A destination the remote has, and one the push creates.
    for has_main in [true, false] {
        let fx = landing_fixture_with(has_main).await;
        fx.server.keep_alive();
        fx.server.set(Mode::LoseOneAnswer);
        land(&fx, "a.txt", &fx.base).await;
        fx.push_row(PushState::Pushed).await;
        assert_eq!(fx.server.updates(), 2, "not sent again");
        assert_eq!(fx.publishes().await, 1);
        fx.assert_nothing_left();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_landing_push_refused_and_unreadable_is_recorded_later() {
    if !has_git() {
        return;
    }
    for has_main in [true, false] {
        let fx = landing_fixture_with(has_main).await;
        fx.server.keep_alive();
        git(&fx.remote, &["config", "http.uploadpack", "false"]);
        fx.server.set(Mode::LoseOneAnswer);
        land(&fx, "a.txt", &fx.base).await;
        let row = fx.push_row(PushState::Refused).await;
        assert_eq!(row.reason, "REMOTE_REJECTED", "{row:#?}");
        assert!(row.hint.contains("could not check"), "{row:#?}");
        git(&fx.remote, &["config", "http.uploadpack", "true"]);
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
        fx.assert_nothing_left();
    }
}

/// A hook can say git's own words over ssh. A git the guard ended, or one
/// whose guard was killed, is not asked.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_s_words_from_a_git_that_was_ended_are_not_read() {
    if !has_git() {
        return;
    }
    for killed in [false, true] {
        let fx = Fixture::with(|config| {
            config.file.publish.timeout = Duration::from_secs(if killed { 60 } else { 5 });
        })
        .await;
        fx.over_ssh(&fx.remote, "");
        let (said, gate) = (fx.tmp.join("said"), fx.tmp.join("gate"));
        reference_transaction(
            &fx.remote,
            "prepared",
            &format!(
                "echo 'fatal: Could not read from remote repository.' >&2\n: > '{}'\nn=0\nwhile [ ! -e '{}' ] && [ $n -lt 1200 ]; do sleep 0.05; n=$((n + 1)); done",
                said.display(),
                gate.display()
            ),
        );
        let ws = fx.workspace("a.txt").await;
        let publishing = publish_in_the_background(&fx, &ws);
        if killed {
            let deadline = Instant::now() + Duration::from_secs(60);
            while !said.exists() {
                assert!(Instant::now() < deadline, "the hook never ran");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            kill_guard(&fx.remote.display().to_string());
        }
        let error = publishing.await.unwrap().unwrap_err();
        let expected = if killed {
            "PUSH_OUTCOME_UNKNOWN"
        } else {
            "PUBLISH_TIMEOUT"
        };
        assert_eq!(reason(&error), expected, "{error:?}");
        assert_unsettled(&error);
        open(&gate);
    }
}

/// Only git's last `fatal:` line says why it ended.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_s_words_before_a_cut_do_not_say_nothing_was_sent() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    fx.over_ssh(&fx.remote, "");
    reference_transaction(
        &fx.remote,
        "committed",
        "echo 'fatal: Could not read from remote repository.' >&2\nkill -9 $PPID",
    );
    let ws = fx.workspace("a.txt").await;
    fx.publish(&ws, "Add a").await.unwrap();
    fx.branch();
    assert_eq!(fx.publishes().await, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repository_that_is_not_there_is_not_done() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    let ws = fx.workspace("a.txt").await;
    let store = fx.repo.root.join(".git");
    let gone = fx.tmp.join("gone.git");
    // A local path.
    git(
        &store,
        &["config", "remote.origin.pushurl", gone.to_str().unwrap()],
    );
    let error = fx.publish(&ws, "Add a").await.unwrap_err();
    assert_eq!(reason(&error), "GIT_PUSH_FAILED", "{error:?}");
    git(&store, &["config", "--unset", "remote.origin.pushurl"]);
    // A path on an ssh server.
    fx.over_ssh(&gone, "");
    let error = fx.publish(&ws, "").await.unwrap_err();
    assert_eq!(reason(&error), "GIT_PUSH_FAILED", "{error:?}");
    // A server that has the push and speaks of a mirror it lacks.
    fx.over_ssh(
        &fx.remote,
        "printf \"fatal: '/srv/mirror.git' does not appear to be a git repository\\n\" >&2",
    );
    reference_transaction(&fx.remote, "committed", "kill -9 $PPID");
    fx.publish(&ws, "").await.unwrap();
    fx.branch();
    assert_eq!(fx.publishes().await, 1);
}

/// A report that is gone is no proof that git never ran.
#[tokio::test(flavor = "multi_thread")]
async fn a_report_that_is_gone_leaves_the_push_unknown() {
    if !has_git() {
        return;
    }
    let fx = Fixture::with(|config| config.file.publish.timeout = Duration::from_secs(5)).await;
    let ws = fx.workspace("a.txt").await;
    let gate = fx.hold_updates();
    let publishing = publish_in_the_background(&fx, &ws);
    fx.server.wait_for_update(1);
    let guards = fx.tmp.join("state/git-guard");
    std::fs::remove_dir_all(&guards).unwrap();
    let error = publishing.await.unwrap().unwrap_err();
    assert_eq!(reason(&error), "PUSH_OUTCOME_UNKNOWN", "{error:?}");
    std::fs::create_dir_all(&guards).unwrap();
    open(&gate);
    let (branch, _) = fx.applied().await;
    fx.fetch(&branch).await.unwrap();
    assert_eq!(fx.publishes().await, 1);
}

/// The remote has a push Reef then cannot write down: that is not a push that
/// failed.
#[tokio::test(flavor = "multi_thread")]
async fn a_landing_push_that_cannot_be_recorded_is_not_called_failed() {
    if !has_git() {
        return;
    }
    let fx = landing_fixture().await;
    // The remote takes the push, and the repository stops taking writes.
    let (operations, hook) = stop_recording(&fx);
    pre_receive(&fx.remote, &hook);
    land(&fx, "a.txt", &fx.base).await;
    let row = fx.push_row(PushState::Retrying).await;
    resume_recording(&operations);
    std::fs::remove_file(fx.remote.join("hooks/pre-receive")).unwrap();
    assert_eq!(row.reason, "PUSH_OUTCOME_UNKNOWN", "{row:#?}");
    assert!(row.hint.contains("took the push"), "{row:#?}");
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
}

/// The first copy of a push is still being applied when the remote refuses the
/// second: the person reads "refused", and the next publish records the first.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_second_copy_of_a_slow_push_is_recorded_later() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    fx.server.keep_alive();
    let ws = fx.workspace("a.txt").await;
    let (running, gate) = (fx.tmp.join("running"), fx.tmp.join("gate"));
    pre_receive(
        &fx.remote,
        &format!(
            "mkdir '{running}' 2>/dev/null || {{ echo 'another push is running' >&2; exit 1; }}\nn=0\nwhile [ ! -e '{gate}' ] && [ $n -lt 1200 ]; do sleep 0.05; n=$((n + 1)); done\nrmdir '{running}'",
            running = running.display(),
            gate = gate.display()
        ),
    );
    fx.server.set(Mode::LoseOneAnswerEarly(running));
    let error = fx.publish(&ws, "Add a").await.unwrap_err();
    assert_eq!(reason(&error), "REMOTE_REJECTED", "{error:?}");
    assert_eq!(fx.server.updates(), 2, "not sent again");
    assert_eq!(fx.pushed(), []);
    open(&gate);
    fx.applied().await;
    write(&ws, "a.txt", "two\n");
    fx.publish(&ws, "").await.unwrap();
    assert_eq!(fx.publishes().await, 2);
    fx.assert_nothing_left();
}

/// The server is believed when it says it has no repository at the push URL's
/// path, and the push is kept all the same: the words are its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_push_answered_with_no_repository_is_recorded_later_if_it_landed() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    let ws = fx.workspace("a.txt").await;
    let spoken = format!(
        "case \"$command\" in git-receive-pack*) printf \"fatal: '{}' does not appear to be a git repository\\n\" >&2;; esac",
        fx.remote.display()
    );
    fx.over_ssh(&fx.remote, &spoken);
    reference_transaction(&fx.remote, "committed", "kill -9 $PPID");
    let error = fx.publish(&ws, "Add a").await.unwrap_err();
    assert_eq!(reason(&error), "GIT_PUSH_FAILED", "{error:?}");
    fx.branch();
    std::fs::remove_file(fx.remote.join("hooks/reference-transaction")).unwrap();
    fx.over_ssh(&fx.remote, "");
    write(&ws, "a.txt", "two\n");
    fx.publish(&ws, "").await.unwrap();
    assert_eq!(fx.publishes().await, 2);
}

/// Where the repository keeps its operations. A file in its place stops every
/// write of one, for root too.
fn stop_recording(fx: &Fixture) -> (PathBuf, String) {
    let operations = fx.repo.root.join(".jj/repo/op_store/operations");
    let path = operations.display();
    let hook = format!("mv '{path}' '{path}.away' && : > '{path}'");
    (operations, hook)
}

fn resume_recording(operations: &Path) {
    std::fs::remove_file(operations).unwrap();
    std::fs::rename(operations.with_extension("away"), operations).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_publish_that_cannot_be_recorded_says_that_publishing_again_records_it() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    let ws = fx.workspace("a.txt").await;
    let (operations, hook) = stop_recording(&fx);
    pre_receive(&fx.remote, &hook);
    let error = fx.publish(&ws, "Add a").await.unwrap_err();
    resume_recording(&operations);
    std::fs::remove_file(fx.remote.join("hooks/pre-receive")).unwrap();
    assert_eq!(reason(&error), "PUSH_OUTCOME_UNKNOWN", "{error:?}");
    let hint = hint(&error);
    assert!(hint.contains("publishing again records it"), "{hint}");
    fx.publish(&ws, "").await.unwrap();
    assert_eq!(fx.publishes().await, 1);
}

/// A row no daemon can read is a push that is never recorded, so it is said.
#[tokio::test(flavor = "multi_thread")]
async fn a_push_written_down_that_cannot_be_read_is_warned_of_once() {
    if !has_git() {
        return;
    }
    let mut installed = Installed::new();
    let client = installed.start().await;
    let fx = Fixture::over(installed.tmp.path().to_owned(), client, None, &[], true).await;
    let ws = fx.workspace("a.txt").await;
    fx.server.set(Mode::CutAfterUpdateThenDown);
    let error = fx.publish(&ws, "Add a").await.unwrap_err();
    assert_eq!(reason(&error), "PUSH_OUTCOME_UNKNOWN", "{error:?}");
    fx.server.set(Mode::Serve);
    let state = installed.tmp.path().join("state");
    let db = rusqlite::Connection::open(state.join("reef.sqlite3")).unwrap();
    let changed = db
        .execute("UPDATE push_attempts SET record = '{}'", [])
        .unwrap();
    assert_eq!(changed, 1);
    let (branch, _) = fx.branch();
    fx.fetch(&branch).await.unwrap();
    fx.fetch(&branch).await.unwrap();
    installed.signal(nix::sys::signal::Signal::SIGTERM);
    let logged: String = std::fs::read_dir(state.join("logs"))
        .unwrap()
        .map(|file| std::fs::read_to_string(file.unwrap().path()).unwrap())
        .collect();
    let warned = logged.matches("cannot read a push written down").count();
    assert_eq!(warned, 1, "{logged}");
}

/// A repository whose `main` pushes what lands on it.
async fn landing_fixture() -> Fixture {
    landing_fixture_with(true).await
}

/// [`landing_fixture`], with `main` on the remote or not.
async fn landing_fixture_with(has_main: bool) -> Fixture {
    let daemon = TestDaemon::start_with(with_identity).await;
    let (tmp, client) = (daemon.tmp.path().to_owned(), daemon.client.clone());
    let policy = "version = 1\n[owners]\nidentities = [\"pat\"]\n[landing]\nchecks = \"proposal\"\npush = \"origin\"\n";
    let files = [("reef-policy.toml", policy)];
    let fx = Fixture::over(tmp, client, Some(daemon), &files, has_main).await;
    // No branch checked out at the root, as docs/landing.md advises.
    std::fs::write(fx.repo.root.join(".git/HEAD"), format!("{}\n", fx.base)).unwrap();
    fx
}

/// Lands a new change adding `path` on `parent`, and returns its commit.
async fn land(fx: &Fixture, path: &str, parent: &str) -> String {
    let change = fx
        .client()
        .edit_files(EditFilesRequest {
            repo: fx.repo.id.clone(),
            target: Some(edit_files_request::Target::NewOn(parent.to_owned())),
            edits: vec![FileEdit {
                path: path.to_owned(),
                action: Some(file_edit::Action::Content(b"one\n".to_vec())),
                executable: None,
            }],
            description: Some(format!("Add {path}")),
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
    change.commit_id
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
        let pid = Pid::from_raw(i32::try_from(child.id()).unwrap());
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
    let mut fx = Fixture::over(installed.tmp.path().to_owned(), client, None, &[], true).await;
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
    let fx = Fixture::over(installed.tmp.path().to_owned(), client, None, &[], true).await;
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
    let fx = Fixture::over(installed.tmp.path().to_owned(), client, None, &[], true).await;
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
