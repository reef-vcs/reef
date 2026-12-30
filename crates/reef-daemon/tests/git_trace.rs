//! A failed fetch, publish or landing push over HTTP keeps git's trace
//! output, and the credential headers in it, out of what Reef returns, logs
//! and stores, whatever the daemon's environment and the user's git
//! configuration ask git to trace. The daemon is its own process, so what
//! the test's shell exports is removed at its start too. The test prints a
//! note and returns when `git` is not on `PATH`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]
#![allow(clippy::print_stderr, reason = "a skip note when git is missing")]

mod common;

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use common::spawned::{SpawnedDaemon, pid};
use common::{RefusingRemote, SECRET_HEADER_VALUE, database_holds, log_files};
use nix::sys::signal::{Signal, kill};
use reef_api::v1::{
    CreateWorkspaceRequest, DestinationPush, EditFilesRequest, FetchGitRemoteRequest, FileEdit,
    IfNotJj, LandChangeRequest, PublishChangeRequest, PushState, TransitionActor,
    TransitionChangeRequest, create_workspace_request, edit_files_request, file_edit,
};
use reef_daemon::client::ClientError;
use reef_testing::git::init_repo;

/// A header value a `git` wrapper passes as an argument.
const WRAPPER_VALUE: &str = "made-up-wrapper-value";
const SECRETS: [&str; 2] = [SECRET_HEADER_VALUE, WRAPPER_VALUE];

fn assert_no_secret(text: &str) {
    for secret in SECRETS {
        assert!(!text.contains(secret), "{text}");
    }
}

/// git's message for a remote that answers 500, and nothing else.
fn assert_short_message(error: &ClientError, expected_reason: &str) {
    let ClientError::Rpc {
        reason, metadata, ..
    } = error
    else {
        panic!("{error:?}");
    };
    assert_eq!(reason, expected_reason, "{error:?}");
    assert_no_secret(&format!("{error:?}"));
    assert_one_line(&metadata["git_stderr"]);
}

fn assert_one_line(stderr: &str) {
    assert!(stderr.starts_with("fatal: unable to access "), "{stderr}");
    assert!(stderr.ends_with("returned error: 500"), "{stderr}");
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
}

struct Registered {
    repo: String,
    /// The commit `main` holds, here and on `origin`.
    base: String,
    /// The repository's git directory.
    store: PathBuf,
}

/// A landing onto `main` is pushed to `origin`.
const POLICY: &str = r#"version = 1

[owners]
identities = ["pat"]

[landing]
checks = "proposal"
push = "origin"
"#;

/// A registered git checkout whose `main` has been pushed to `origin`.
async fn register_with_origin(daemon: &SpawnedDaemon) -> Registered {
    let root = daemon.root().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let base = init_repo(
        &root,
        &[("README.md", "hello\n"), ("reef-policy.toml", POLICY)],
    );
    let origin = daemon.root().join("remote.git");
    let store = root.join(".git");
    let git = |args: &[&str]| {
        let status = Command::new("git")
            .arg("--git-dir")
            .arg(&store)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    };
    let status = Command::new("git")
        .args(["init", "--bare", "--quiet"])
        .arg(&origin)
        .status()
        .unwrap();
    assert!(status.success());
    git(&["remote", "add", "origin", origin.to_str().unwrap()]);
    git(&["push", "--quiet", "origin", "main"]);
    git(&["fetch", "--quiet", "origin"]);
    // No branch checked out at the root, as docs/landing.md advises.
    std::fs::write(store.join("HEAD"), format!("{base}\n")).unwrap();
    let repo = daemon
        .client
        .register_repository(&root, IfNotJj::InitAlongsideGit)
        .await
        .unwrap()
        .repository
        .unwrap()
        .id;
    Registered { repo, base, store }
}

/// Lands a new change on `base`, and returns `main`'s push once it has
/// failed.
async fn land_and_fail_to_push(
    daemon: &SpawnedDaemon,
    repo: &str,
    base: String,
) -> DestinationPush {
    let change = daemon
        .client
        .edit_files(EditFilesRequest {
            repo: repo.to_owned(),
            target: Some(edit_files_request::Target::NewOn(base)),
            edits: vec![FileEdit {
                path: "landed.txt".to_owned(),
                action: Some(file_edit::Action::Content(b"landed\n".to_vec())),
                executable: None,
            }],
            description: Some("Add a file".to_owned()),
            ..EditFilesRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap();
    daemon
        .client
        .transition_change(TransitionChangeRequest {
            repo: repo.to_owned(),
            revision: change.commit_id.clone(),
            to: reef_api::v1::LifecycleState::Proposed.into(),
            actor: TransitionActor::Agent.into(),
            ..TransitionChangeRequest::default()
        })
        .await
        .unwrap();
    daemon
        .client
        .land_change(LandChangeRequest {
            repo: repo.to_owned(),
            revision: change.commit_id,
            wait_ms: 60_000,
            actor: TransitionActor::Agent.into(),
            ..LandChangeRequest::default()
        })
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let pushes = daemon.client.list_pushes(repo).await.unwrap();
        if let Some(push) = pushes
            .iter()
            .find(|push| push.state() == PushState::Retrying)
        {
            return push.clone();
        }
        assert!(Instant::now() < deadline, "{pushes:#?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// A `git` in `dir` that passes [`WRAPPER_VALUE`] in a header of its own.
fn git_wrapper(dir: &Path) -> PathBuf {
    let path = dir.join("git-with-header");
    std::fs::write(
        &path,
        format!(
            "#!/bin/sh\nexec git -c \"http.extraHeader=X-Wrapper-Token: {WRAPPER_VALUE}\" \"$@\"\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

// `GIT_CURL_VERBOSE` turns curl's trace on by existing, and a `trace2`
// target of 2 in the user's configuration is git's stderr, and
// `GIT_TRACE_PERFORMANCE` prints git's arguments.
#[tokio::test(flavor = "multi_thread")]
async fn failed_git_calls_keep_secret_headers_out() {
    if Command::new("git").arg("--version").output().is_err() {
        eprintln!("skipping: git is not on PATH");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let global = tmp.path().join("gitconfig");
    std::fs::write(
        &global,
        "[trace2]\n\tnormalTarget = 2\n\teventTarget = 2\n\tperfTarget = 2\n\tconfigParams = http.*\n",
    )
    .unwrap();
    let wrapper = git_wrapper(tmp.path());
    let mut daemon = SpawnedDaemon::spawn_with_env(
        &[
            ("GIT_CURL_VERBOSE", "1"),
            ("GIT_TRACE_PERFORMANCE", "1"),
            ("GIT_TRACE_SETUP", "1"),
            ("GIT_TRACE_REFS", "1"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_CONFIG_GLOBAL", global.to_str().unwrap()),
            ("REEF_LOG", "debug"),
        ],
        |config| {
            "Pat Example".clone_into(&mut config.identity.name);
            config.identity.email = Some("pat@example.com".to_owned());
            wrapper
                .to_str()
                .unwrap()
                .clone_into(&mut config.gc.git_executable);
        },
    )
    .await;

    let Registered { repo, base, store } = register_with_origin(&daemon).await;
    let remote = RefusingRemote::start();
    remote.replace_origin(&store);

    let fetched = daemon
        .client
        .fetch_git_remote(FetchGitRemoteRequest {
            repo: repo.clone(),
            branches: vec!["main".to_owned()],
            ..FetchGitRemoteRequest::default()
        })
        .await
        .unwrap_err();
    assert!(remote.received_secret(), "git sent no header to leak");
    assert_short_message(&fetched, "GIT_FETCH_FAILED");

    let ws = daemon
        .client
        .create_workspace(CreateWorkspaceRequest {
            repo: repo.clone(),
            owner: "agent@test".to_owned(),
            start: Some(create_workspace_request::Start::NewOn(base.clone())),
            ..CreateWorkspaceRequest::default()
        })
        .await
        .unwrap()
        .workspace
        .unwrap();
    std::fs::write(format!("{}/note.txt", ws.path), "a\n").unwrap();
    let published = daemon
        .client
        .publish_change(PublishChangeRequest {
            workspace: ws.id,
            revision: "@".to_owned(),
            description: "A note".to_owned(),
            ..PublishChangeRequest::default()
        })
        .await
        .unwrap_err();
    assert_short_message(&published, "GIT_PUSH_FAILED");

    // A landing push keeps git's stderr in its row, which `ListPushes`
    // serves.
    let push = land_and_fail_to_push(&daemon, &repo, base).await;
    assert_no_secret(&push.git_stderr);
    assert_one_line(&push.git_stderr);
    assert!(database_holds(
        &daemon.state_dir,
        "fatal: unable to access "
    ));

    // SIGTERM, so the log file is flushed.
    kill(pid(daemon.pid), Signal::SIGTERM).unwrap();
    while daemon.is_running() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let stderr = daemon.stderr_tail(usize::MAX).join("\n");
    assert!(stderr.contains("publish failed"), "{stderr}");
    assert_no_secret(&stderr);
    for file in log_files(&daemon.state_dir) {
        assert_no_secret(&std::fs::read_to_string(&file).unwrap());
    }
    for secret in SECRETS {
        assert!(!database_holds(&daemon.state_dir, secret));
    }
}
