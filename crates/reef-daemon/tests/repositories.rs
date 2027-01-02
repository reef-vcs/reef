//! `Repository.backend` (R4.03 PR 7, ADR 0128 decision 12): the object
//! backend is read from the loaded repository's store, never stored in the
//! daemon's database, and a Reef-backend repository registers without a
//! `.git`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

mod common;

use common::{GIT_ONLY, TestBackend, TestDaemon, init_synthetic_repo_on};
use reef_api::v1::IfNotJj;
use reef_daemon::testing::{RegisterHold, hold_registrations, registrations_reached};
use reef_testing::synth::Preset;

#[tokio::test(flavor = "multi_thread")]
async fn backend_is_read_from_the_repository() {
    let daemon = TestDaemon::start().await;
    let git_root = daemon.tmp.path().join("git-repo");
    let reef_root = daemon.tmp.path().join("reef-repo");
    let git_at = git_root.clone();
    let reef_at = reef_root.clone();
    tokio::task::spawn_blocking(move || {
        init_synthetic_repo_on(&git_at, Preset::Small, GIT_ONLY);
        init_synthetic_repo_on(&reef_at, Preset::Small, TestBackend::Reef);
    })
    .await
    .unwrap();
    assert!(
        !reef_root.join(".git").exists(),
        "a Reef repository has no .git"
    );

    let registered_git = daemon
        .client
        .register_repository(&git_root, IfNotJj::Fail)
        .await
        .unwrap();
    let git = registered_git.repository.unwrap();
    assert_eq!(git.backend, "git");
    assert!(!git.colocated);

    // Registration succeeds without `.git` when store/type is reef.
    let registered_reef = daemon
        .client
        .register_repository(&reef_root, IfNotJj::Fail)
        .await
        .unwrap();
    let reef = registered_reef.repository.unwrap();
    assert_eq!(reef.backend, "reef");
    assert!(!reef.colocated);
    assert!(!registered_reef.initialized_jj);

    for (id, backend) in [(&git.id, "git"), (&reef.id, "reef")] {
        let got = daemon
            .client
            .get_repository(id)
            .await
            .unwrap()
            .repository
            .unwrap();
        assert_eq!(got.backend, backend);
        let listed = daemon.client.list_repositories().await.unwrap();
        let found = listed.iter().find(|repo| repo.id == *id).unwrap();
        assert_eq!(found.backend, backend);
    }

    // The backend is not a column of the daemon's database.
    let conn = rusqlite::Connection::open(&daemon.config.paths.db).unwrap();
    let mut statement = conn.prepare("PRAGMA table_info(repositories)").unwrap();
    let columns: Vec<String> = statement
        .query_map([], |row| row.get::<_, String>(1))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(
        !columns.iter().any(|column| column == "backend"),
        "repositories has no backend column: {columns:?}"
    );
    drop(statement);
    drop(conn);

    // Reloading the daemon reads them from the repositories again.
    let daemon = daemon.restart().await;
    for (id, backend) in [(&git.id, "git"), (&reef.id, "reef")] {
        let got = daemon
            .client
            .get_repository(id)
            .await
            .unwrap()
            .repository
            .unwrap();
        assert_eq!(got.backend, backend);
        let listed = daemon.client.list_repositories().await.unwrap();
        let found = listed.iter().find(|repo| repo.id == *id).unwrap();
        assert_eq!(found.backend, backend);
    }
}

// A registration's repository is open before anyone can find it, so a forget
// at the same moment leaves no thread behind (#812).
#[tokio::test(flavor = "multi_thread")]
async fn a_forget_during_a_registration_finds_nothing() {
    let daemon = TestDaemon::start().await;
    let root = daemon.tmp.path().join("repo");
    let at = root.clone();
    tokio::task::spawn_blocking(move || init_synthetic_repo_on(&at, Preset::Small, GIT_ONLY))
        .await
        .unwrap();

    let hold = hold_registrations(RegisterHold::BeforeRow).await;
    let (client, at) = (daemon.client.clone(), root.clone());
    let registration =
        tokio::spawn(async move { client.register_repository(&at, IfNotJj::Fail).await });
    registrations_reached(RegisterHold::BeforeRow, 1).await;
    let forgotten = daemon
        .client
        .forget_repository(root.to_str().unwrap())
        .await;
    drop(hold);
    let registered = registration.await.unwrap().unwrap().repository.unwrap();

    let error = forgotten.expect_err("there is nothing to forget yet");
    assert!(
        error.to_string().contains("repository containing"),
        "{error}"
    );
    let listed = daemon.client.list_repositories().await.unwrap();
    assert_eq!(listed, [registered]);
}
