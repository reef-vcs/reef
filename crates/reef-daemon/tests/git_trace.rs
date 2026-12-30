//! A failed push or fetch over HTTP keeps git's trace output, and the
//! credential headers in it, out of what Reef returns, logs and stores,
//! whatever the daemon's environment and the user's git configuration ask
//! git to trace. The test prints a note and returns when `git` is not on
//! `PATH`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]
#![allow(clippy::print_stderr, reason = "a skip note when git is missing")]

mod common;

use std::path::PathBuf;
use std::process::Command;

use common::spawned::{SpawnedDaemon, pid};
use common::{RefusingRemote, SECRET_HEADER_VALUE, database_holds, log_files};
use nix::sys::signal::{Signal, kill};
use reef_api::v1::{
    CreateWorkspaceRequest, FetchGitRemoteRequest, IfNotJj, PublishChangeRequest,
    create_workspace_request,
};
use reef_daemon::client::ClientError;
use reef_testing::git::init_repo;

/// git's message for a remote that answers 500, and nothing else.
fn assert_short_message(error: &ClientError, expected_reason: &str) {
    let ClientError::Rpc {
        reason, metadata, ..
    } = error
    else {
        panic!("{error:?}");
    };
    assert_eq!(reason, expected_reason, "{error:?}");
    let shown = format!("{error:?}");
    assert!(!shown.contains(SECRET_HEADER_VALUE), "{shown}");
    let stderr = &metadata["git_stderr"];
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

/// A registered git checkout whose `main` has been pushed to `origin`.
async fn register_with_origin(daemon: &SpawnedDaemon) -> Registered {
    let root = daemon.root().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let base = init_repo(&root, &[("README.md", "hello\n")]);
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

// `GIT_CURL_VERBOSE` turns curl's trace on by existing, and a `trace2`
// target of 2 in the user's configuration is git's stderr.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_push_and_fetch_keep_secret_headers_out() {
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
    let mut daemon = SpawnedDaemon::spawn_with_env(
        &[
            ("GIT_CURL_VERBOSE", "1"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_CONFIG_GLOBAL", global.to_str().unwrap()),
            ("REEF_LOG", "debug"),
        ],
        |config| {
            "Pat Example".clone_into(&mut config.identity.name);
            config.identity.email = Some("pat@example.com".to_owned());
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
            repo,
            owner: "agent@test".to_owned(),
            start: Some(create_workspace_request::Start::NewOn(base)),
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

    // SIGTERM, so the log file is flushed.
    kill(pid(daemon.pid), Signal::SIGTERM).unwrap();
    while daemon.is_running() {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let stderr = daemon.stderr_tail(usize::MAX).join("\n");
    assert!(stderr.contains("publish failed"), "{stderr}");
    assert!(!stderr.contains(SECRET_HEADER_VALUE), "{stderr}");
    for file in log_files(&daemon.state_dir) {
        let log = std::fs::read_to_string(&file).unwrap();
        assert!(!log.contains(SECRET_HEADER_VALUE), "{log}");
    }
    assert!(!database_holds(&daemon.state_dir, SECRET_HEADER_VALUE));
}
