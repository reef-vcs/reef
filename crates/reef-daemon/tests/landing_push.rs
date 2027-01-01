//! Pushing landed history to a git remote (R3.17, the brief's tests 5 to
//! 14) end to end: a daemon over a colocated git checkout whose `origin` is
//! a bare git repository on disk, and whose `main` has a policy that says
//! `[landing] push = "origin"`. Someone else's push is a commit written
//! into the bare repository directly; an offline remote is the bare
//! repository moved away. Each test prints a note and returns when `git` is
//! not on `PATH`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]
#![allow(clippy::print_stderr, reason = "a skip note when git is missing")]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use reef_api::v1::{
    self, AbandonChangeRequest, AddEvidenceRequest, CreateWorkspaceRequest, EditFilesRequest,
    FileEdit, GetChangeRequest, GetProvenanceRequest, IfNotJj, LandChangeRequest,
    LandingOutcome as Outcome, ListOperationsRequest, ListProvenanceRequest, OperationFilter,
    OperationKind, PublishChangeRequest, PushLandedRequest, PushState, TransitionChangeRequest,
    UploadArtifactRequest, create_workspace_request, edit_files_request, file_edit,
    get_provenance_request,
};
use reef_daemon::client::{Client, ClientError};
use reef_daemon::config::Config;
use reef_daemon::db::SCHEMA_VERSION;
use reef_daemon::maintenance::restore::{RestoreOptions, restore};
use reef_daemon::testing::{SyntheticRepo, TestDaemon, no_automatic_snapshots, test_settings};
use reef_evidence::{Artifact, Claim, Outcome as EvidenceOutcome, SigningKey, TreeDigest};
use reef_lib::jj::settings::Identity;
use reef_testing::git::init_repo;

const NAME: &str = "Pat Example";
const EMAIL: &str = "pat@example.com";

const POLICY: &str = r#"version = 1

[owners]
identities = ["pat"]

[landing]
checks = "proposal"
push = "origin"
"#;

/// `[history] message = "summary"` with the default trailers `change` and
/// `landing`: docs/policy.md says the summarizer writes the change's own
/// description and those trailers, and nothing else. With `agents` or
/// `signoffs` on, Reef writes `Reef-Agent` and `Reviewed-by` names into
/// messages by design (landing/history.rs), though the records stay local.
/// The conflict tier is `land`: this test does not exercise conflict
/// approval, and the assignment follower may record the abandoned change's
/// conflict before the next edit resolves it.
const HISTORY_POLICY: &str = r#"version = 1

[owners]
identities = ["pat"]

[conflicts]
tier = "land"

[landing]
checks = "proposal"
push = "origin"

[history]
message = "summary"
trailers = ["change", "landing"]
"#;

fn has_git() -> bool {
    let found = Command::new("git").arg("--version").output().is_ok();
    if !found {
        eprintln!("skipping: git is not on PATH");
    }
    found
}

/// Runs git on the git directory `dir` with an identity; `index` is a
/// private index file for plumbing.
fn git_at(dir: &Path, index: Option<&Path>, args: &[&str], input: Option<&str>) -> String {
    use std::io::Write as _;
    let mut command = Command::new("git");
    command
        .arg("--git-dir")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Robin")
        .env("GIT_AUTHOR_EMAIL", "robin@example.com")
        .env("GIT_COMMITTER_NAME", "Robin")
        .env("GIT_COMMITTER_EMAIL", "robin@example.com")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", index);
    }
    let mut child = command.spawn().unwrap();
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
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn git(dir: &Path, args: &[&str]) -> String {
    git_at(dir, None, args, None)
}

fn git_lines(dir: &Path, args: &[&str]) -> Vec<String> {
    git(dir, args)
        .lines()
        .map(|line| line.trim_end().to_owned())
        .collect()
}

/// The repository at `root`, loaded at its head with jj-lib.
fn load_jj(root: &Path) -> std::sync::Arc<ReadonlyRepo> {
    use jj_lib::default_backend_factories::{
        default_backend_factories, default_working_copy_factories,
    };
    let settings = test_settings();
    let workspace = jj_lib::default_backend_factories::default_workspace_loader_factory()
        .create(root)
        .unwrap()
        .load(
            &settings,
            &default_backend_factories(),
            &default_working_copy_factories(),
        )
        .unwrap();
    pollster::block_on(workspace.repo_loader().load_at_head(None)).unwrap()
}

/// `commit` rebased onto `onto` outside the daemon, as `jj rebase -r`
/// would; the new commit's id.
fn rebase(root: &Path, commit: &str, onto: &str) -> String {
    let repo = load_jj(root);
    let mut tx = repo.start_transaction();
    let store = tx.repo().store().clone();
    let old = pollster::block_on(store.get_commit_async(&CommitId::try_from_hex(commit).unwrap()))
        .unwrap();
    let new = pollster::block_on(jj_lib::rewrite::rebase_commit(
        tx.repo_mut(),
        old.clone(),
        vec![CommitId::try_from_hex(onto).unwrap()],
    ))
    .unwrap();
    tx.repo_mut()
        .set_rewritten_commit(old.id().clone(), new.id().clone());
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    pollster::block_on(tx.commit("rebase")).unwrap();
    new.id().hex()
}

/// A daemon with a real identity and no automatic snapshots.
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
    daemon: TestDaemon,
    repo: SyntheticRepo,
    /// The bare remote.
    remote: PathBuf,
    /// The repository's git directory.
    store: PathBuf,
    /// The commit `main` holds, here and on the remote.
    base: String,
}

impl Fixture {
    async fn new() -> Fixture {
        Fixture::with(with_identity).await
    }

    async fn with(configure: impl FnOnce(&mut Config)) -> Fixture {
        Fixture::with_policy(POLICY, configure).await
    }

    async fn with_policy(policy: &str, configure: impl FnOnce(&mut Config)) -> Fixture {
        let daemon = TestDaemon::start_with(configure).await;
        let root = daemon.tmp.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let base = init_repo(
            &root,
            &[("README.md", "hello\n"), ("reef-policy.toml", policy)],
        );
        let remote = daemon.tmp.path().join("remote.git");
        let status = Command::new("git")
            .args(["init", "--bare", "--quiet"])
            .arg(&remote)
            .status()
            .unwrap();
        assert!(status.success());
        let store = root.join(".git");
        git(
            &store,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        git(&store, &["push", "--quiet", "origin", "main"]);
        git(&store, &["fetch", "--quiet", "origin"]);
        git(&remote, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        // No branch checked out at the root, as docs/landing.md advises.
        std::fs::write(store.join("HEAD"), format!("{base}\n")).unwrap();
        let registered = daemon
            .client
            .register_repository(&root, IfNotJj::InitAlongsideGit)
            .await
            .unwrap();
        let repo = SyntheticRepo {
            root: root.canonicalize().unwrap(),
            id: registered.repository.unwrap().id,
        };
        Fixture {
            daemon,
            repo,
            remote,
            store,
            base,
        }
    }

    fn client(&self) -> &Client {
        &self.daemon.client
    }

    /// The remote's `main`.
    fn remote_main(&self) -> String {
        git(&self.remote, &["rev-parse", "refs/heads/main"])
    }

    /// Someone else pushes a commit writing `file` on top of the remote's
    /// `main`; its id.
    fn foreign_push(&self, file: &str, contents: &str) -> String {
        let index = self.daemon.tmp.path().join("foreign-index");
        let parent = self.remote_main();
        git_at(&self.remote, Some(&index), &["read-tree", &parent], None);
        let blob = git_at(
            &self.remote,
            None,
            &["hash-object", "-w", "--stdin"],
            Some(contents),
        );
        git_at(
            &self.remote,
            Some(&index),
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("100644,{blob},{file}"),
            ],
            None,
        );
        let tree = git_at(&self.remote, Some(&index), &["write-tree"], None);
        let commit = git_at(
            &self.remote,
            None,
            &[
                "commit-tree",
                &tree,
                "-p",
                &parent,
                "-m",
                &format!("Theirs {file}"),
            ],
            None,
        );
        git(&self.remote, &["update-ref", "refs/heads/main", &commit]);
        let _ = std::fs::remove_file(index);
        commit
    }

    /// The remote taken offline (moved away), and back.
    fn offline(&self) -> PathBuf {
        let away = self.remote.with_extension("away");
        std::fs::rename(&self.remote, &away).unwrap();
        away
    }

    fn online(&self, away: &Path) {
        std::fs::rename(away, &self.remote).unwrap();
    }

    /// A new change on `on` writing `file`, described.
    async fn change(&self, on: &str, file: &str) -> v1::Change {
        self.change_writing(on, file, "landed\n", &format!("Add {file}"))
            .await
    }

    /// A new change on `on` writing `contents` to `file`, described.
    async fn change_writing(
        &self,
        on: &str,
        file: &str,
        contents: &str,
        description: &str,
    ) -> v1::Change {
        self.client()
            .edit_files(EditFilesRequest {
                repo: self.repo.id.clone(),
                target: Some(edit_files_request::Target::NewOn(on.to_owned())),
                edits: vec![FileEdit {
                    path: file.to_owned(),
                    action: Some(file_edit::Action::Content(contents.as_bytes().to_vec())),
                    executable: None,
                }],
                description: Some(description.to_owned()),
                ..EditFilesRequest::default()
            })
            .await
            .unwrap()
            .change
            .unwrap()
    }

    async fn propose(&self, commit: &str) {
        self.client()
            .transition_change(TransitionChangeRequest {
                repo: self.repo.id.clone(),
                revision: commit.to_owned(),
                to: v1::LifecycleState::Proposed.into(),
                // An agent's, so `batch_wait` fills the batch: an anonymous
                // request is a person's and does not wait (R3.21).
                actor: v1::TransitionActor::Agent.into(),
                ..TransitionChangeRequest::default()
            })
            .await
            .unwrap();
    }

    async fn land(&self, commit: &str) -> Result<v1::Landing, ClientError> {
        self.land_waiting(commit, 60_000).await
    }

    async fn land_waiting(&self, commit: &str, wait_ms: u32) -> Result<v1::Landing, ClientError> {
        self.propose(commit).await;
        self.client()
            .land_change(LandChangeRequest {
                repo: self.repo.id.clone(),
                revision: commit.to_owned(),
                wait_ms,
                actor: v1::TransitionActor::Agent.into(),
                ..LandChangeRequest::default()
            })
            .await
            .map(|response| response.landing.unwrap())
    }

    async fn operation_count(&self) -> usize {
        self.client()
            .list_operations_page(ListOperationsRequest {
                repo: self.repo.id.clone(),
                page_size: 1_000,
                ..ListOperationsRequest::default()
            })
            .await
            .unwrap()
            .operations
            .len()
    }

    async fn main(&self) -> v1::Change {
        self.client()
            .get_change(GetChangeRequest {
                repo: self.repo.id.clone(),
                revision: "main".to_owned(),
                skip_snapshot: true,
                ..GetChangeRequest::default()
            })
            .await
            .unwrap()
            .change
            .unwrap()
    }

    async fn push_state(&self) -> v1::DestinationPush {
        let pushes = self.client().list_pushes(&self.repo.id).await.unwrap();
        assert_eq!(pushes.len(), 1, "{pushes:#?}");
        pushes.into_iter().next().unwrap()
    }

    /// Waits until main's push state is `state`.
    async fn wait_for(&self, state: PushState) -> v1::DestinationPush {
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            let pushes = self.client().list_pushes(&self.repo.id).await.unwrap();
            if let Some(push) = pushes.into_iter().find(|push| push.state() == state) {
                return push;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "main never reached {state:?}: {:#?}",
                self.client().list_pushes(&self.repo.id).await.unwrap()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn push_now(&self) -> v1::PushLandedResponse {
        self.client()
            .push_landed(PushLandedRequest {
                repo: self.repo.id.clone(),
                destination: "main".to_owned(),
                wait: true,
            })
            .await
            .unwrap()
    }

    async fn publish_operations(&self) -> usize {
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
}

fn reason(error: &ClientError) -> String {
    match error {
        ClientError::Rpc { reason, .. } => reason.clone(),
        other => panic!("{other:?}"),
    }
}

// 5. A landing reaches the bare remote fast forward; `reef land`'s
// response carries the push; the push is one `publish` operation; the
// remote-tracking bookmark keeps its tracking state.
#[tokio::test(flavor = "multi_thread")]
async fn land_then_push() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    let change = fx.change(&fx.base, "a.txt").await;
    let landing = fx.land(&change.commit_id).await.unwrap();
    assert_eq!(landing.outcome(), Outcome::Landed, "{landing:#?}");
    let push = landing.push.clone().unwrap();
    assert_eq!(push.state(), PushState::Pushed, "{landing:#?}");
    assert_ne!(push.operation_id, "");
    let landed = fx.main().await.commit_id;
    assert_eq!(fx.remote_main(), landed);
    let state = fx.push_state().await;
    assert_eq!(state.state(), PushState::Pushed);
    assert_eq!(state.git_remote, "origin");
    assert_eq!(state.local_commit_id, landed);
    assert_eq!(state.remote_commit_id, landed);
    assert_eq!(fx.publish_operations().await, 1);
    // A second landing waits for its own push too (the row already said
    // `pushed` before it).
    let second = fx.change(&landed, "b.txt").await;
    let landing = fx.land(&second.commit_id).await.unwrap();
    assert_eq!(
        landing.push.as_ref().map(v1::LandingPush::state),
        Some(PushState::Pushed),
        "{landing:#?}"
    );
    let landed = fx.main().await.commit_id;
    assert_eq!(fx.remote_main(), landed);
    assert_eq!(fx.publish_operations().await, 2);
    // Pushing again is up to date and writes nothing.
    let again = fx.push_now().await;
    assert_eq!(again.push.unwrap().state(), PushState::Pushed);
    assert!(again.operation.is_none());
    assert_eq!(fx.publish_operations().await, 2);
}

// 7. Someone else pushes on top of what Reef pushed: the next batch's fetch
// follows it, lands on top, and pushes fast forward; `main` is never
// conflicted.
#[tokio::test(flavor = "multi_thread")]
async fn remote_ahead_is_followed() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    // Every batch fetches: no window after the last fetch or push.
    fx.daemon
        .handle
        .state()
        .pushes
        .set_fetch_window(Duration::ZERO);
    let first = fx.change(&fx.base, "a.txt").await;
    fx.land(&first.commit_id).await.unwrap();
    let theirs = fx.foreign_push("theirs.txt", "theirs\n");
    let landed = fx.main().await.commit_id;
    let second = fx.change(&landed, "b.txt").await;
    let landing = fx.land(&second.commit_id).await.unwrap();
    assert_eq!(landing.outcome(), Outcome::Landed, "{landing:#?}");
    let main = fx.main().await;
    assert_eq!(
        main.parent_commit_ids,
        std::slice::from_ref(&theirs),
        "landed on theirs"
    );
    let pushed = fx.wait_for(PushState::Pushed).await;
    assert_eq!(fx.remote_main(), main.commit_id);
    assert_eq!(pushed.remote_commit_id, main.commit_id);
}

// 8. A remote ahead whose policy file changed is not followed: refused
// with REMOTE_POLICY_CHANGED, `main` unchanged.
#[tokio::test(flavor = "multi_thread")]
async fn remote_policy_change_is_not_followed() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    // A first push records the destination as pushing, so fetches follow it.
    assert_eq!(fx.push_now().await.push.unwrap().state(), PushState::Pushed);
    fx.foreign_push("reef-policy.toml", &format!("{POLICY}# changed\n"));
    // `reef fetch` sees the remote ahead and does not follow it.
    let fetched = fx
        .client()
        .fetch_git_remote(v1::FetchGitRemoteRequest {
            repo: fx.repo.id.clone(),
            branches: vec!["main".to_owned()],
            ..v1::FetchGitRemoteRequest::default()
        })
        .await
        .unwrap()
        .fetched
        .unwrap();
    assert!(!fetched.branches[0].local_moved);
    assert!(
        fetched
            .notes
            .iter()
            .any(|note| note.contains("reef-policy.toml")),
        "{fetched:#?}"
    );
    assert_eq!(fx.main().await.commit_id, fx.base);
    let response = fx.push_now().await;
    let push = response.push.unwrap();
    assert_eq!(push.state(), PushState::Refused, "{push:#?}");
    assert_eq!(push.reason, "REMOTE_POLICY_CHANGED");
    assert_ne!(push.hint, "");
    assert_eq!(fx.main().await.commit_id, fx.base);
}

// 9 and 10. Offline: the landing lands and `reef land` succeeds; the push
// retries with backoff. Back online after someone else pushed on the old
// base: the push is rejected, the fetch leaves `main` unconflicted, and the
// state is `diverged` with the remote's head; another landing still lands.
#[tokio::test(flavor = "multi_thread")]
async fn offline_then_diverged() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    let away = fx.offline();
    let change = fx.change(&fx.base, "a.txt").await;
    let landing = fx.land(&change.commit_id).await.unwrap();
    assert_eq!(landing.outcome(), Outcome::Landed);
    let retrying = fx.wait_for(PushState::Retrying).await;
    assert_eq!(retrying.attempts, 1);
    assert!(retrying.next_attempt_at.is_some());
    assert_eq!(retrying.unpushed_count, 1);
    assert_ne!(retrying.reason, "");
    fx.online(&away);
    let theirs = fx.foreign_push("theirs.txt", "theirs\n");
    let response = fx.push_now().await;
    let push = response.push.unwrap();
    assert_eq!(push.state(), PushState::Diverged, "{push:#?}");
    assert_eq!(push.reason, "BRANCH_DIVERGED");
    assert!(push.remote_head.starts_with(&theirs[..12]), "{push:#?}");
    assert_eq!(push.unpushed_count, 1);
    let main = fx.main().await;
    assert!(!main.conflict);
    assert_eq!(fx.remote_main(), theirs);
    // Landings go on locally.
    let more = fx.change(&main.commit_id, "b.txt").await;
    assert_eq!(
        fx.land(&more.commit_id).await.unwrap().outcome(),
        Outcome::Landed
    );
}

// 10. Offline, then back with nothing else pushed: `PushLanded` pushes and
// marks the landing.
#[tokio::test(flavor = "multi_thread")]
async fn offline_then_back() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    let away = fx.offline();
    let change = fx.change(&fx.base, "a.txt").await;
    fx.land(&change.commit_id).await.unwrap();
    fx.wait_for(PushState::Retrying).await;
    fx.online(&away);
    let response = fx.push_now().await;
    assert_eq!(response.push.unwrap().state(), PushState::Pushed);
    assert!(response.operation.is_some());
    assert_eq!(fx.remote_main(), fx.main().await.commit_id);
}

// 11. A hook on the remote that declines: refused, REMOTE_REJECTED, no
// retry without a trigger.
#[tokio::test(flavor = "multi_thread")]
async fn refused_by_remote() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    let hook = fx.remote.join("hooks/pre-receive");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, "#!/bin/sh\necho 'main is protected' >&2\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let change = fx.change(&fx.base, "a.txt").await;
    fx.land(&change.commit_id).await.unwrap();
    let refused = fx.wait_for(PushState::Refused).await;
    assert_eq!(refused.reason, "REMOTE_REJECTED");
    assert!(refused.next_attempt_at.is_none());
}

/// Puts the retry of the only push row in the database at `path` off by an
/// hour, so that no attempt rewrites the row while a test reads it.
fn put_off_retry(path: &Path) {
    let rows = rusqlite::Connection::open(path)
        .unwrap()
        .execute(
            "UPDATE destination_pushes SET next_attempt_at = next_attempt_at + 3600000",
            [],
        )
        .unwrap();
    assert_eq!(rows, 1);
}

/// Makes the database at `path` one a daemon without migration 0057 wrote,
/// its push row holding `stderr`.
fn without_0057(path: &Path, stderr: &str) {
    let conn = rusqlite::Connection::open(path).unwrap();
    let records = conn
        .execute(
            "DELETE FROM meta WHERE key = 'migration:0057_clear_push_stderr'",
            [],
        )
        .unwrap();
    assert_eq!(records, 1);
    conn.pragma_update(None, "user_version", SCHEMA_VERSION - 1)
        .unwrap();
    let rows = conn
        .execute("UPDATE destination_pushes SET git_stderr = ?1", [stderr])
        .unwrap();
    assert_eq!(rows, 1);
}

// Through 0.5.1 a push row's `git_stderr` could hold a credential. Opening
// the database empties it, in a restored older backup too, and leaves the
// rest of the failure and its retry schedule.
#[tokio::test(flavor = "multi_thread")]
async fn an_upgrade_clears_stored_git_stderr() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    fx.offline();
    let change = fx.change(&fx.base, "a.txt").await;
    fx.land(&change.commit_id).await.unwrap();
    fx.wait_for(PushState::Retrying).await;
    let repo = fx.repo.id.clone();
    let stopped = fx.daemon.stop_keeping().await;
    let database = stopped.config.paths.db.clone();
    put_off_retry(&database);

    let daemon = stopped.start().await;
    let mut cleared = daemon.client.list_pushes(&repo).await.unwrap().remove(0);
    cleared.git_stderr = String::new();
    assert_ne!(cleared.reason, "");
    assert_ne!(cleared.message, "");
    assert!(cleared.next_attempt_at.is_some());
    let backup = daemon.tmp.path().join("backup");
    let mut steps = daemon.client.backup(&backup, "").await.unwrap();
    while steps.message().await.unwrap().is_some() {}
    let stopped = daemon.stop_keeping().await;

    let stored = "made-up stored trace";
    without_0057(&database, stored);
    without_0057(&backup.join("reef.sqlite3"), stored);
    let daemon = stopped.start().await;
    let pushes = daemon.client.list_pushes(&repo).await.unwrap();
    assert_eq!(pushes, [cleared.clone()]);
    let stopped = daemon.stop_keeping().await;

    let options = RestoreOptions {
        into: stopped.config.paths.state_dir.clone(),
        repo: None,
        root: None,
        force: true,
        lease: stopped.config.file.lease.clone(),
        settings: test_settings(),
    };
    tokio::task::spawn_blocking(move || restore(&backup, &options))
        .await
        .unwrap()
        .unwrap();
    let daemon = stopped.start().await;
    let pushes = daemon.client.list_pushes(&repo).await.unwrap();
    assert_eq!(pushes, [cleared]);
}

// 12. A push whose record was lost (the remote already at the head, Reef's
// view stale): pushed again, up to date at git, and recorded.
#[tokio::test(flavor = "multi_thread")]
async fn lost_record_is_repaired() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    let away = fx.offline();
    let change = fx.change(&fx.base, "a.txt").await;
    fx.land(&change.commit_id).await.unwrap();
    fx.wait_for(PushState::Retrying).await;
    fx.online(&away);
    let landed = fx.main().await.commit_id;
    // As if a push reached the remote and the daemon stopped before its
    // record.
    git(
        &fx.store,
        &[
            "push",
            "--quiet",
            "origin",
            &format!("{landed}:refs/heads/main"),
        ],
    );
    let response = fx.push_now().await;
    let push = response.push.unwrap();
    assert_eq!(push.state(), PushState::Pushed, "{push:#?}");
    assert_eq!(push.remote_commit_id, landed);
}

// 14. The default identity refuses a landing onto a pushing destination;
// `[publish] landings = false` lands and reads `disabled`; a destination
// that does not push is DESTINATION_NOT_PUSHED for PushLanded.
#[tokio::test(flavor = "multi_thread")]
async fn identity_and_switches() {
    if !has_git() {
        return;
    }
    let fx = Fixture::with(no_automatic_snapshots).await;
    let change = fx.change(&fx.base, "a.txt").await;
    let error = fx.land(&change.commit_id).await.unwrap_err();
    assert_eq!(reason(&error), "IDENTITY_UNSET");

    let fx = Fixture::with(|config| {
        with_identity(config);
        config.file.publish.landings = false;
    })
    .await;
    let change = fx.change(&fx.base, "a.txt").await;
    let landing = fx.land(&change.commit_id).await.unwrap();
    assert_eq!(landing.outcome(), Outcome::Landed);
    let disabled = fx.wait_for(PushState::Disabled).await;
    assert_eq!(disabled.reason, "PUBLISH_DISABLED");
    assert_eq!(fx.remote_main(), fx.base);
    // Off means no git at all: no fetch before the batch either.
    let fetches = fx
        .client()
        .list_operations_page(ListOperationsRequest {
            repo: fx.repo.id.clone(),
            filter: Some(OperationFilter {
                kinds: vec![OperationKind::Fetch.into()],
                ..OperationFilter::default()
            }),
            ..ListOperationsRequest::default()
        })
        .await
        .unwrap()
        .operations;
    assert!(fetches.is_empty(), "{fetches:#?}");

    let error = fx
        .client()
        .push_landed(PushLandedRequest {
            repo: fx.repo.id.clone(),
            destination: "nope".to_owned(),
            wait: true,
        })
        .await
        .unwrap_err();
    assert_eq!(reason(&error), "DESTINATION_NOT_FOUND");
}

// The review's bug 2: a fetch of another remote never moves a destination
// that pushes to `origin`.
#[tokio::test(flavor = "multi_thread")]
async fn other_remote_is_not_followed() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    assert_eq!(fx.push_now().await.push.unwrap().state(), PushState::Pushed);
    let upstream = fx.daemon.tmp.path().join("upstream.git");
    let status = Command::new("git")
        .args(["clone", "--bare", "--quiet"])
        .arg(&fx.remote)
        .arg(&upstream)
        .status()
        .unwrap();
    assert!(status.success());
    git(
        &fx.store,
        &["remote", "add", "upstream", upstream.to_str().unwrap()],
    );
    // Someone pushes to upstream's main.
    let index = fx.daemon.tmp.path().join("upstream-index");
    git_at(&upstream, Some(&index), &["read-tree", &fx.base], None);
    let tree = git_at(&upstream, Some(&index), &["write-tree"], None);
    let theirs = git_at(
        &upstream,
        None,
        &["commit-tree", &tree, "-p", &fx.base, "-m", "Upstream"],
        None,
    );
    git(&upstream, &["update-ref", "refs/heads/main", &theirs]);
    let fetched = fx
        .client()
        .fetch_git_remote(v1::FetchGitRemoteRequest {
            repo: fx.repo.id.clone(),
            git_remote: "upstream".to_owned(),
            branches: vec!["main".to_owned()],
            ..v1::FetchGitRemoteRequest::default()
        })
        .await
        .unwrap()
        .fetched
        .unwrap();
    assert!(!fetched.branches[0].local_moved, "{fetched:#?}");
    assert_eq!(fx.main().await.commit_id, fx.base);
}

// 6. Three changes in one batch: one land operation, one push.
#[tokio::test(flavor = "multi_thread")]
async fn batch_is_one_push() {
    if !has_git() {
        return;
    }
    let policy = POLICY.replace(
        "checks = \"proposal\"",
        "checks = \"proposal\"\nbatch_max = 3\nbatch_wait = \"3s\"",
    );
    let fx = Fixture::with_policy(&policy, with_identity).await;
    let mut changes = Vec::new();
    for file in ["a.txt", "b.txt", "c.txt"] {
        let change = fx.change(&fx.base, file).await;
        fx.land_waiting(&change.commit_id, 0).await.unwrap();
        changes.push(change);
    }
    let pushed = fx.wait_for(PushState::Pushed).await;
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        let landings = fx
            .client()
            .list_landings(
                v1::ListLandingsRequest {
                    repo: fx.repo.id.clone(),
                    ..v1::ListLandingsRequest::default()
                },
                0,
            )
            .await
            .unwrap()
            .items;
        let carried = landings
            .iter()
            .filter(|landing| {
                landing
                    .push
                    .as_ref()
                    .is_some_and(|push| push.state() == PushState::Pushed)
            })
            .count();
        if carried == 3 {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{landings:#?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(fx.publish_operations().await, 1);
    assert_eq!(fx.remote_main(), pushed.local_commit_id);
}

// 13. No loop: after a landing and its push, nothing else is written.
#[tokio::test(flavor = "multi_thread")]
async fn no_loop() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    let change = fx.change(&fx.base, "a.txt").await;
    fx.land(&change.commit_id).await.unwrap();
    fx.wait_for(PushState::Pushed).await;
    let before = fx.operation_count().await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(fx.operation_count().await, before);
    assert_eq!(fx.publish_operations().await, 1);
}

// #479: a landing destination is not a branch a change is published to,
// with or without force, even with no branch of its name on the remote:
// `release` stays where its landing left it.
#[tokio::test(flavor = "multi_thread")]
async fn a_destination_is_not_published_to() {
    if !has_git() {
        return;
    }
    let fx = Fixture::with_policy(&POLICY.replace("push = \"origin\"\n", ""), with_identity).await;
    git(&fx.store, &["branch", "release", &fx.base]);
    let fix = fx.change(&fx.base, "r.txt").await;
    fx.client()
        .transition_change(TransitionChangeRequest {
            repo: fx.repo.id.clone(),
            revision: fix.commit_id.clone(),
            to: v1::LifecycleState::Proposed.into(),
            destination: "release".to_owned(),
            ..TransitionChangeRequest::default()
        })
        .await
        .unwrap();
    let landing = fx
        .client()
        .land_change(LandChangeRequest {
            repo: fx.repo.id.clone(),
            revision: fix.commit_id.clone(),
            wait_ms: 60_000,
            ..LandChangeRequest::default()
        })
        .await
        .unwrap()
        .landing
        .unwrap();
    assert_eq!(landing.outcome(), Outcome::Landed, "{landing:#?}");
    let release = async || {
        fx.client()
            .get_change(GetChangeRequest {
                repo: fx.repo.id.clone(),
                revision: "release".to_owned(),
                skip_snapshot: true,
                ..GetChangeRequest::default()
            })
            .await
            .unwrap()
            .change
            .unwrap()
            .commit_id
    };
    assert_eq!(release().await, fix.commit_id);
    let draft = fx.change(&fix.commit_id, "ungated.txt").await;
    for force in [true, false] {
        let refused = fx
            .client()
            .publish_change(PublishChangeRequest {
                repo: fx.repo.id.clone(),
                revision: draft.commit_id.clone(),
                branch: "release".to_owned(),
                force,
                ..PublishChangeRequest::default()
            })
            .await
            .unwrap_err();
        assert_eq!(
            reason(&refused),
            "BRANCH_NOT_PUBLISHABLE",
            "force {force}: {refused:?}"
        );
        assert_eq!(
            refused.metadata().get("why").map(String::as_str),
            Some("destination"),
            "force {force}: {refused:?}"
        );
        assert_eq!(release().await, fix.commit_id, "force {force}");
    }
}

// #667: evidence, provenance and conflicts stay local when landed history
// is pushed to an ordinary git remote. This holds under the default
// `[history]` trailers; `agents` and `signoffs` put names into messages by
// design, while the records stay local.
#[tokio::test(flavor = "multi_thread")]
#[allow(
    clippy::too_many_lines,
    reason = "one scene holding all three local-only kinds, then every assertion on the remote"
)]
async fn a_push_carries_no_evidence_provenance_or_conflicts() {
    if !has_git() {
        return;
    }
    let fx = Fixture::with_policy(HISTORY_POLICY, with_identity).await;
    let client = fx.client();

    // An open conflict on a change that is never landed.
    let left = fx
        .change_writing(&fx.base, "open.txt", "one\nfrom left\nthree\n", "Left")
        .await;
    let right = fx
        .change_writing(&fx.base, "open.txt", "one\nfrom right\nthree\n", "Right")
        .await;
    let open_conflict = rebase(&fx.repo.root, &right.commit_id, &left.commit_id);
    let open_change = client
        .get_change(GetChangeRequest {
            repo: fx.repo.id.clone(),
            revision: open_conflict.clone(),
            skip_snapshot: true,
            ..GetChangeRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap();
    assert!(open_change.conflict, "{open_change:#?}");
    assert_eq!(open_change.change_id, right.change_id);

    // A conflicted commit in the landed change's history, later resolved by
    // an edit: `resolved` is rewritten from `conflicted` (same change id).
    let first = fx
        .change_writing(
            &fx.base,
            "conflict.txt",
            "one\nfrom first\nthree\n",
            "First",
        )
        .await;
    let second = fx
        .change_writing(
            &fx.base,
            "conflict.txt",
            "one\nfrom second\nthree\n",
            "Second",
        )
        .await;
    let conflicted = rebase(&fx.repo.root, &second.commit_id, &first.commit_id);
    let resolved = client
        .edit_files(EditFilesRequest {
            repo: fx.repo.id.clone(),
            target: Some(edit_files_request::Target::Revision(conflicted.clone())),
            edits: vec![FileEdit {
                path: "conflict.txt".to_owned(),
                action: Some(file_edit::Action::Content(
                    b"one\nresolved\nthree\n".to_vec(),
                )),
                executable: None,
            }],
            description: Some("Add resolved.txt".to_owned()),
            ..EditFilesRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap();
    assert_eq!(resolved.change_id, second.change_id);
    assert!(!resolved.conflict, "{resolved:#?}");
    assert_ne!(resolved.commit_id, conflicted);
    // Abandon `first` so the landed change sits on `main`, not on a draft
    // change below it in a stack; its rewrite conflicts and is resolved
    // again, still leaving the conflicted commits in its history.
    client
        .abandon_change(AbandonChangeRequest {
            repo: fx.repo.id.clone(),
            revision: first.commit_id.clone(),
            ..AbandonChangeRequest::default()
        })
        .await
        .unwrap();
    let resolved = client
        .edit_files(EditFilesRequest {
            repo: fx.repo.id.clone(),
            target: Some(edit_files_request::Target::Revision(
                resolved.change_id.clone(),
            )),
            edits: vec![FileEdit {
                path: "conflict.txt".to_owned(),
                action: Some(file_edit::Action::Content(
                    b"one\nresolved\nthree\n".to_vec(),
                )),
                executable: None,
            }],
            description: Some("Add resolved.txt".to_owned()),
            ..EditFilesRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap();
    assert_eq!(resolved.change_id, second.change_id);
    assert!(!resolved.conflict, "{resolved:#?}");
    assert_eq!(resolved.parent_commit_ids, std::slice::from_ref(&fx.base));

    // Provenance records for its snapshots: a workspace on the resolved
    // change writes twice.
    let ws = client
        .create_workspace(CreateWorkspaceRequest {
            repo: fx.repo.id.clone(),
            owner: "pat".to_owned(),
            start: Some(create_workspace_request::Start::Change(
                resolved.commit_id.clone(),
            )),
            ..CreateWorkspaceRequest::default()
        })
        .await
        .unwrap()
        .workspace
        .unwrap();
    std::fs::write(Path::new(&ws.path).join("a.txt"), "landed\n").unwrap();
    let first_snapshot = client.snapshot_workspace("", &ws.id, "").await.unwrap();
    assert!(first_snapshot.changed);
    std::fs::write(Path::new(&ws.path).join("b.txt"), "second\n").unwrap();
    let second_snapshot = client.snapshot_workspace("", &ws.id, "").await.unwrap();
    assert!(second_snapshot.changed);
    assert_ne!(first_snapshot.commit_id, second_snapshot.commit_id);
    let change = client
        .get_change(GetChangeRequest {
            repo: fx.repo.id.clone(),
            revision: second_snapshot.commit_id.clone(),
            skip_snapshot: true,
            ..GetChangeRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap();
    assert_eq!(change.change_id, resolved.change_id);
    assert_eq!(change.description.trim_end(), "Add resolved.txt");
    assert!(!change.conflict, "{change:#?}");

    let records = client
        .list_provenance(
            ListProvenanceRequest {
                repo: fx.repo.id.clone(),
                change_ids: vec![change.change_id.clone()],
                ..ListProvenanceRequest::default()
            },
            0,
        )
        .await
        .unwrap()
        .items;
    assert_eq!(records.len(), 2, "{records:#?}");
    let recorded_commits: BTreeSet<&str> = records
        .iter()
        .map(|record| record.commit_id.as_str())
        .collect();
    assert!(
        recorded_commits.contains(first_snapshot.commit_id.as_str()),
        "{records:#?}"
    );
    assert!(
        recorded_commits.contains(second_snapshot.commit_id.as_str()),
        "{records:#?}"
    );
    let mut provenance_envelopes = Vec::new();
    for record in &records {
        let got = client
            .get_provenance(GetProvenanceRequest {
                repo: fx.repo.id.clone(),
                target: Some(get_provenance_request::Target::Id(record.id.clone())),
                ..GetProvenanceRequest::default()
            })
            .await
            .unwrap()
            .record
            .unwrap();
        assert_ne!(got.envelope, Vec::<u8>::new());
        provenance_envelopes.push(got.envelope);
    }

    // Evidence on the change being landed, naming an uploaded artifact.
    let artifact_bytes = b"reef issue 667 test log\n";
    let artifact_sha = reef_evidence::sha256_hex(artifact_bytes);
    let uploaded = client
        .upload_artifact(UploadArtifactRequest {
            repo: fx.repo.id.clone(),
            sha256: artifact_sha.clone(),
            size: u64::try_from(artifact_bytes.len()).unwrap(),
            offset: 0,
            data: artifact_bytes.to_vec(),
        })
        .await
        .unwrap();
    assert!(uploaded.artifact.is_some(), "{uploaded:?}");
    let signer = SigningKey::from_seed(&[7; 32]).unwrap();
    let at = |seconds| std::time::UNIX_EPOCH + Duration::from_secs(seconds);
    let claim = Claim {
        kind: "test".to_owned(),
        result: EvidenceOutcome::Pass,
        target: Some("unit".to_owned()),
        started_on: at(1_793_872_800),
        finished_on: at(1_793_872_872),
        artifacts: vec![Artifact {
            name: "test.log".to_owned(),
            sha256: artifact_sha,
            uri: None,
            media_type: Some("text/plain".to_owned()),
        }],
        annotations: serde_json::Map::new(),
    };
    let envelope = claim
        .sign(&TreeDigest::git(&change.tree_id).unwrap(), &signer)
        .unwrap()
        .to_bytes();
    let added = client
        .add_evidence(AddEvidenceRequest {
            repo: fx.repo.id.clone(),
            envelope,
            public_key: signer.public_key().spki().to_vec(),
            revision: change.commit_id.clone(),
            ..AddEvidenceRequest::default()
        })
        .await
        .unwrap();
    assert!(added.created);
    let evidence_id = added.evidence.unwrap().evidence_id;
    let stored = client
        .get_evidence(&fx.repo.id, &evidence_id)
        .await
        .unwrap()
        .evidence
        .unwrap();
    assert_eq!(stored.change_ids, std::slice::from_ref(&change.change_id));
    let stored_envelope = stored.envelope;
    assert_ne!(stored_envelope, Vec::<u8>::new());

    // Land and wait for the push.
    let landing = fx.land(&change.commit_id).await.unwrap();
    assert_eq!(landing.outcome(), Outcome::Landed, "{landing:#?}");
    let push = landing.push.clone().unwrap();
    assert_eq!(push.state(), PushState::Pushed, "{landing:#?}");
    let landed = fx.main().await.commit_id;
    assert_eq!(fx.remote_main(), landed);

    // Only the destination branch: no refs/jj/*, refs/notes/*, refs/reef/*.
    let refs = git(
        &fx.remote,
        &["for-each-ref", "--format=%(refname) %(objectname)"],
    );
    assert_eq!(refs, format!("refs/heads/main {landed}"));

    // [history] message = "summary", trailers = ["change", "landing"]:
    // the change's description and those two trailers, nothing else.
    let message = git(&fx.remote, &["show", "-s", "--format=%B", &landed]);
    let expected = format!(
        "Add resolved.txt\n\nReef-Change: {}\nReef-Landing: {}",
        change.change_id, landing.id
    );
    assert_eq!(message, expected);

    // Compare every object id in the remote's store, reachable or not (a
    // host still serves an unreferenced object by id), with the ids the
    // landed commit reaches.
    let landed_objects = git_lines(&fx.store, &["rev-list", "--objects", &landed]);
    let landed_ids: BTreeSet<&str> = landed_objects
        .iter()
        .filter_map(|line| line.split(' ').next())
        .collect();
    let remote_store = git_lines(
        &fx.remote,
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objectname)",
        ],
    );
    let remote_ids: BTreeSet<&str> = remote_store.iter().map(String::as_str).collect();
    assert_eq!(
        remote_ids, landed_ids,
        "remote object store holds objects the landed commit does not reach"
    );
    let remote_objects = git_lines(&fx.remote, &["rev-list", "--objects", "--all"]);

    // jj 0.47 stores a conflicted commit's git tree with `.jjconflict-base-0`
    // and `.jjconflict-side-0`/`-1` subtrees, `JJ-CONFLICT-README`, and the
    // materialized file; its term trees live in the `jj:trees` header. Both
    // conflict trees exist locally and neither may reach the remote.
    for conflict_commit in [&open_conflict, &conflicted] {
        let tree = git(
            &fx.store,
            &["rev-parse", &format!("{conflict_commit}^{{tree}}")],
        );
        assert_eq!(git(&fx.store, &["cat-file", "-t", &tree]), "tree");
        assert!(
            !remote_ids.contains(tree.as_str()),
            "conflict tree {tree} reached the remote"
        );
        let local_objects = git_lines(&fx.store, &["rev-list", "--objects", conflict_commit]);
        assert!(
            local_objects
                .iter()
                .any(|line| line.contains(".jjconflict-side-0")),
            "{local_objects:#?}"
        );
        assert!(
            local_objects
                .iter()
                .any(|line| line.ends_with(" JJ-CONFLICT-README")),
            "{local_objects:#?}"
        );
    }
    for line in &remote_objects {
        let path = line.split_once(' ').map_or("", |(_, path)| path);
        assert!(
            !path.starts_with(".jjconflict-"),
            "conflict path on remote: {line}"
        );
        assert_ne!(
            path, "JJ-CONFLICT-README",
            "conflict readme on remote: {line}"
        );
    }

    // The stored evidence envelope, the artifact's bytes, and every stored
    // provenance envelope are absent from the remote by git blob id.
    let git_blob = |bytes: &[u8]| {
        let text = std::str::from_utf8(bytes).unwrap();
        git_at(&fx.remote, None, &["hash-object", "--stdin"], Some(text))
    };
    let envelope_blob = git_blob(&stored_envelope);
    assert!(
        !remote_ids.contains(envelope_blob.as_str()),
        "evidence envelope blob {envelope_blob} reached the remote"
    );
    let artifact_blob = git_blob(artifact_bytes);
    assert!(
        !remote_ids.contains(artifact_blob.as_str()),
        "artifact blob {artifact_blob} reached the remote"
    );
    for envelope in &provenance_envelopes {
        let blob = git_blob(envelope);
        assert!(
            !remote_ids.contains(blob.as_str()),
            "provenance envelope blob {blob} reached the remote"
        );
    }
}

// A landing reads git's refs whoever holds jj's lock on syncing with them: one
// that went on with what it had would push what was taken off `main`.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_taken_off_main_is_not_pushed_while_the_sync_lock_is_held() {
    if !has_git() {
        return;
    }
    let fx = Fixture::new().await;
    let change = fx.change(&fx.base, "a.txt").await;
    let tree = format!("{}^{{tree}}", fx.base);
    let args = ["commit-tree", &tree, "-p", &fx.base, "-m", "removed"];
    let removed = git(&fx.store, &args);
    git(&fx.store, &["update-ref", "refs/heads/main", &removed]);
    // Proposing imports it.
    fx.propose(&change.commit_id).await;
    git(&fx.store, &["update-ref", "refs/heads/main", &fx.base]);
    let lock = fx.repo.root.join(".jj/repo/git_import_export.lock");
    let held = std::fs::File::create(&lock).unwrap();
    held.try_lock().unwrap();

    let landing = fx
        .client()
        .land_change(LandChangeRequest {
            repo: fx.repo.id.clone(),
            revision: change.commit_id.clone(),
            wait_ms: 60_000,
            actor: v1::TransitionActor::Agent.into(),
            ..LandChangeRequest::default()
        })
        .await
        .unwrap()
        .landing
        .unwrap();

    assert_eq!(landing.outcome(), Outcome::Landed, "{landing:#?}");
    let pushed = git_lines(&fx.remote, &["log", "--format=%H", "main"]);
    assert_eq!(pushed.len(), 2, "{pushed:?}");
    assert!(!pushed.contains(&removed), "{pushed:?}");
}
