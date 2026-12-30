//! Ids saved before a repository was migrated to the Reef backend (R4.03 PR 9d-1, ADR 0128
//! decisions 14 to 16): what a checked pair grants, and that nothing else grants it.
//!
//! `reef repo migrate` is not built yet (PR 9f), so [`migrate_stopped`] does what its swap and
//! database step do for the rows these tests read.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reef_api::v1::IfNotJj;
use reef_api::v1::{
    self, AddEvidenceRequest, CreateIdentityRequest, EditFilesRequest, EvaluatePolicyRequest,
    FileEdit, IdentityKind as Kind, LandChangeRequest, LandingOutcome, LifecycleState as State,
    ListEvidenceRequest, PolicyDecision, RebaseChangeRequest, SignedEvidence,
    TransitionChangeRequest, edit_files_request, file_edit,
};
use reef_daemon::client::Client;
use reef_daemon::maintenance::restore::{RestoreOptions, restore};
use reef_daemon::testing::{
    TestBackend, TestDaemon, init_synthetic_repo_on, no_automatic_snapshots, test_settings,
};
use reef_evidence::session::Actor;
use reef_evidence::{Claim, Outcome as Verdict, SigningKey, TreeDigest};
use reef_lib::jj::migrate::{MigrateOptions, STAGING_DIR, migrate};
use reef_pack::{Converted, MapKind, MigrationRecord, ObjectCache};
use reef_testing::git::{blob, commit_tree, raw_tree};
use reef_testing::synth::Preset;
use serde_json::Map;

const CHECKS: &str = r#"
version = 1

[owners]
identities = ["alice"]

[landing]
checks = "proposal"

[attestors.local]
identities = ["alice"]
actors = ["executor"]

[[require]]
name = "checks"
kinds = ["lint"]
attestors = ["local"]

[[signoff]]
name = "review"
paths = ["**"]
identities = ["alice"]
"#;

const CARRIED: &str = r#"
[[transfer]]
name = "reviewed"
from = "earlier"
kinds = ["signoff", "lint"]
"#;

/// A registered colocated git repository whose `main` holds the policy.
struct Fixture {
    daemon: TestDaemon,
    root: PathBuf,
    repo: String,
    main: String,
}

/// What a fixture's `main` holds beside the policy.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Trees {
    /// A directory entry spelled `040000`, which git's encoding can give back.
    Padded,
    /// That directory also holds an entry whose mode is of no type, which a Reef tree
    /// cannot hold: the pair of every tree and commit holding it stays a claim.
    Unpairable,
}

async fn fixture(policy: &str, trees: Trees) -> Fixture {
    let daemon = TestDaemon::start_with(|config| {
        no_automatic_snapshots(config);
        config.file.history.enabled = false;
    })
    .await;
    daemon.handle.state().manager.scheduler().pause_watcher();
    let root = daemon.tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    gix::init(&root).unwrap();
    std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    let main = commit_tree(
        &root,
        "refs/heads/main",
        &main_tree(&root, policy, trees),
        None,
    );
    let registered = daemon
        .client
        .register_repository(&root, IfNotJj::InitAlongsideGit)
        .await
        .unwrap()
        .repository
        .unwrap();
    daemon
        .client
        .create_identity(CreateIdentityRequest {
            name: "alice".to_owned(),
            kind: Kind::Person.into(),
            ..CreateIdentityRequest::default()
        })
        .await
        .unwrap();
    Fixture {
        repo: registered.id,
        root,
        main,
        daemon,
    }
}

fn main_tree(root: &Path, policy: &str, trees: Trees) -> String {
    let file = blob(root, b"a file\n");
    // In a directory no later commit edits: jj writes the trees it changes with plain modes.
    let mode = match trees {
        Trees::Padded => "100644",
        Trees::Unpairable => "1100644",
    };
    let inner = raw_tree(root, &[(mode, b"f.txt", &file)]);
    let policy = blob(root, policy.as_bytes());
    raw_tree(
        root,
        &[
            ("040000", b"padded", &inner),
            ("100644", b"reef-policy.toml", &policy),
        ],
    )
}

fn edits(files: &[(&str, &str)]) -> Vec<FileEdit> {
    files
        .iter()
        .map(|(path, text)| FileEdit {
            path: (*path).to_owned(),
            action: Some(file_edit::Action::Content(text.as_bytes().to_vec())),
            executable: None,
        })
        .collect()
}

async fn commit_on(client: &Client, repo: &str, on: &str, files: &[(&str, &str)]) -> v1::Change {
    client
        .edit_files(EditFilesRequest {
            repo: repo.to_owned(),
            target: Some(edit_files_request::Target::NewOn(on.to_owned())),
            edits: edits(files),
            ..EditFilesRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap()
}

async fn bookmark(root: &Path, name: &str, commit: &str) {
    let (root, name, commit) = (root.to_owned(), name.to_owned(), commit.to_owned());
    tokio::task::spawn_blocking(move || {
        use jj_lib::backend::CommitId;
        use jj_lib::default_backend_factories::{
            default_backend_factories, default_working_copy_factories,
        };
        use jj_lib::op_store::RefTarget;
        use jj_lib::ref_name::RefName;
        let workspace = jj_lib::default_backend_factories::default_workspace_loader_factory()
            .create(&root)
            .unwrap()
            .load(
                &test_settings(),
                &default_backend_factories(),
                &default_working_copy_factories(),
            )
            .unwrap();
        let repo = pollster::block_on(workspace.repo_loader().load_at_head(None)).unwrap();
        let mut tx = repo.start_transaction();
        tx.repo_mut().set_local_bookmark_target(
            RefName::new(&name),
            RefTarget::normal(CommitId::try_from_hex(&commit).unwrap()),
        );
        pollster::block_on(tx.commit("bookmark set")).unwrap();
    })
    .await
    .unwrap();
}

async fn transition(client: &Client, repo: &str, revision: &str) {
    client
        .transition_change(TransitionChangeRequest {
            repo: repo.to_owned(),
            revision: revision.to_owned(),
            to: State::Proposed.into(),
            destination: "main".to_owned(),
            actor: v1::TransitionActor::Agent.into(),
            ..TransitionChangeRequest::default()
        })
        .await
        .unwrap();
}

fn signed(kind: &str, digest: &TreeDigest, key: &SigningKey) -> SignedEvidence {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let started = UNIX_EPOCH + Duration::from_secs(secs);
    let claim = Claim {
        kind: kind.to_owned(),
        result: Verdict::Pass,
        target: None,
        started_on: started,
        finished_on: started + Duration::from_secs(1),
        artifacts: Vec::new(),
        annotations: Map::new(),
    };
    SignedEvidence {
        envelope: claim.sign(digest, key).unwrap().to_bytes(),
        public_key: key.public_key().spki().to_vec(),
    }
}

/// Alice's sign-off and a passing lint on `at`'s tree, each linked to `at`'s commit.
async fn review(client: &Client, repo: &str, at: &v1::Change) {
    for (kind, actor) in [("signoff", Actor::Human), ("lint", Actor::Executor)] {
        let key = client
            .issue_session_key("alice", actor, None, "")
            .await
            .unwrap()
            .signing_key;
        let evidence = signed(kind, &TreeDigest::git(&at.tree_id).unwrap(), &key);
        client
            .add_evidence(AddEvidenceRequest {
                repo: repo.to_owned(),
                workspace: String::new(),
                envelope: evidence.envelope,
                public_key: evidence.public_key,
                revision: at.commit_id.clone(),
            })
            .await
            .unwrap();
    }
}

async fn get_change(client: &Client, repo: &str, revision: &str) -> v1::Change {
    client
        .get_change(v1::GetChangeRequest {
            repo: repo.to_owned(),
            revision: revision.to_owned(),
            ..v1::GetChangeRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap()
}

async fn evaluate(client: &Client, repo: &str, revision: &str) -> v1::PolicyEvaluation {
    client
        .evaluate_policy(EvaluatePolicyRequest {
            repo: repo.to_owned(),
            revision: revision.to_owned(),
            skip_snapshot: true,
            ..EvaluatePolicyRequest::default()
        })
        .await
        .unwrap()
        .evaluation
        .unwrap()
}

/// What PR 9f will do with the daemon stopped, for what these tests read: convert, swap the
/// stores, and in `reef.sqlite3` rewrite a `Map` column through the record and a
/// `MapCheckedPairs` column through `git_map`.
async fn migrate_stopped(mut fixture: Fixture) -> Fixture {
    let stopped = fixture.daemon.stop_keeping().await;
    let state_dir = stopped.config.paths.state_dir.clone();
    let root = fixture.root.clone();
    tokio::task::spawn_blocking(move || {
        let cancel = AtomicBool::new(false);
        let options = MigrateOptions {
            min_free_bytes: 0,
            cancel: &cancel,
        };
        pollster::block_on(migrate(&root, &test_settings(), options, &mut |_| {})).unwrap();
        std::fs::rename(root.join(".jj/repo"), root.join(".jj/repo.git-backend")).unwrap();
        std::fs::rename(root.join(STAGING_DIR), root.join(".jj/repo")).unwrap();
        rewrite_rows(&state_dir, &root.join(".jj/repo/store/reef"));
    })
    .await
    .unwrap();
    fixture.daemon = stopped.start().await;
    fixture
        .daemon
        .handle
        .state()
        .manager
        .scheduler()
        .pause_watcher();
    fixture
}

fn rewrite_rows(state_dir: &Path, store: &Path) {
    let cache = ObjectCache::open(store).unwrap();
    let record = MigrationRecord::open(store).unwrap();
    let conn = rusqlite::Connection::open(state_dir.join("reef.sqlite3")).unwrap();
    conn.execute("UPDATE repositories SET colocated = 0", [])
        .unwrap();
    for (table, column, kind, checked_only) in [
        ("evidence_links", "commit_id", MapKind::Commit, true),
        ("evidence_links", "base_tree_id", MapKind::Tree, true),
        ("lifecycle", "commit_id", MapKind::Commit, false),
    ] {
        let mut found = conn
            .prepare(&format!(
                "SELECT DISTINCT {column} FROM {table} WHERE {column} IS NOT NULL"
            ))
            .unwrap();
        let ids: Vec<String> = found
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        for old in ids {
            let git = gix::ObjectId::from_hex(old.as_bytes()).unwrap();
            let new = if checked_only {
                cache.git_map().to_reef(kind, git.as_bytes()).unwrap()
            } else {
                record
                    .get(kind, git.as_bytes())
                    .unwrap()
                    .map(|row| row.reef_id)
            };
            if let Some(new) = new {
                conn.execute(
                    &format!("UPDATE {table} SET {column} = ?1 WHERE {column} = ?2"),
                    [new.hex(), old],
                )
                .unwrap();
            }
        }
    }
}

/// A change of `a.txt` on `main`, proposed, reviewed, rebased onto a moved `main` and
/// proposed again: the review carries to where it is now. Returns what was reviewed.
async fn carried_review(fixture: &Fixture) -> v1::Change {
    let (client, repo) = (&fixture.daemon.client, fixture.repo.as_str());
    let x = commit_on(client, repo, &fixture.main, &[("a.txt", "x\n")]).await;
    transition(client, repo, &x.change_id).await;
    review(client, repo, &x).await;
    let moved = commit_on(client, repo, &fixture.main, &[("b.txt", "b\n")]).await;
    bookmark(&fixture.root, "main", &moved.commit_id).await;
    let now = client
        .rebase_change(RebaseChangeRequest {
            repo: repo.to_owned(),
            revision: x.change_id.clone(),
            onto: "main".to_owned(),
            skip_fetch: true,
            ..RebaseChangeRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap();
    assert_ne!(now.commit_id, x.commit_id);
    transition(client, repo, &x.change_id).await;
    x
}

mod migrate {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn old_evidence_still_satisfies_policy() {
        let fixture = fixture(CHECKS, Trees::Padded).await;
        let (client, repo) = (&fixture.daemon.client, fixture.repo.as_str());
        let change = commit_on(client, repo, &fixture.main, &[("a.txt", "a\n")]).await;
        review(client, repo, &change).await;
        let before = evaluate(client, repo, &change.commit_id).await;
        assert_eq!(before.decision(), PolicyDecision::Allow, "{before:#?}");

        let fixture = migrate_stopped(fixture).await;
        let (client, repo) = (&fixture.daemon.client, fixture.repo.as_str());
        let now = get_change(client, repo, &change.change_id).await;
        assert_eq!(now.commit_id.len(), 64, "{now:?}");
        for revision in [&change.commit_id, &now.commit_id] {
            let after = evaluate(client, repo, revision).await;
            assert_eq!(after.decision(), PolicyDecision::Allow, "{after:#?}");
        }

        let listed = client
            .list_evidence(
                ListEvidenceRequest {
                    repo: repo.to_owned(),
                    change_id: change.change_id.clone(),
                    ..ListEvidenceRequest::default()
                },
                100,
            )
            .await
            .unwrap()
            .items;
        assert_eq!(listed.len(), 2, "{listed:#?}");
        assert!(
            listed
                .iter()
                .all(|e| e.tree_digest == "gitTree" && e.tree_id == change.tree_id && e.current),
            "{listed:#?}"
        );
        let on_tree = client
            .list_evidence(
                ListEvidenceRequest {
                    repo: repo.to_owned(),
                    tree_id: now.tree_id.clone(),
                    ..ListEvidenceRequest::default()
                },
                100,
            )
            .await
            .unwrap()
            .items;
        assert_eq!(on_tree.len(), 2, "{on_tree:#?}");
        fixture.daemon.stop().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_sign_off_given_on_a_git_id_still_lands_its_change() {
        let fixture = fixture(CHECKS, Trees::Padded).await;
        let (client, repo) = (&fixture.daemon.client, fixture.repo.as_str());
        let change = commit_on(client, repo, &fixture.main, &[("a.txt", "a\n")]).await;
        review(client, repo, &change).await;

        let fixture = migrate_stopped(fixture).await;
        let (client, repo) = (&fixture.daemon.client, fixture.repo.as_str());
        transition(client, repo, &change.commit_id).await;
        let landing = client
            .land_change(LandChangeRequest {
                repo: repo.to_owned(),
                revision: change.commit_id.clone(),
                wait_ms: 60_000,
                actor: v1::TransitionActor::Agent.into(),
                ..LandChangeRequest::default()
            })
            .await
            .unwrap()
            .landing
            .unwrap();
        assert_eq!(landing.outcome(), LandingOutcome::Landed, "{landing:#?}");
        fixture.daemon.stop().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_carried_sign_off_still_carries() {
        let fixture = fixture(&format!("{CHECKS}{CARRIED}"), Trees::Padded).await;
        let x = carried_review(&fixture).await;
        let before = evaluate(&fixture.daemon.client, &fixture.repo, &x.change_id).await;
        assert_eq!(before.decision(), PolicyDecision::Allow, "{before:#?}");

        let fixture = migrate_stopped(fixture).await;
        let after = evaluate(&fixture.daemon.client, &fixture.repo, &x.change_id).await;
        assert_eq!(after.decision(), PolicyDecision::Allow, "{after:#?}");
        assert!(
            after.rules.iter().any(|rule| !rule.transferred.is_empty()),
            "{after:#?}"
        );
        fixture.daemon.stop().await;
    }
}

mod alias {
    use super::*;

    /// A commit and tree the record knows, and `git_map` does not, grant nothing: not a
    /// sign-off, not passing evidence, not a carried approval. A record row that claims to
    /// be checked changes nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_record_only_translation_never_satisfies() {
        let fixture = fixture(&format!("{CHECKS}{CARRIED}"), Trees::Unpairable).await;
        let x = carried_review(&fixture).await;
        let now = get_change(&fixture.daemon.client, &fixture.repo, &x.change_id).await;
        for revision in [&x.change_id, &now.commit_id] {
            let before = evaluate(&fixture.daemon.client, &fixture.repo, revision).await;
            assert_eq!(before.decision(), PolicyDecision::Allow, "{before:#?}");
        }

        let fixture = migrate_stopped(fixture).await;
        let (client, repo) = (&fixture.daemon.client, fixture.repo.as_str());
        let store = fixture.root.join(".jj/repo/store/reef");
        let after = get_change(client, repo, &x.change_id).await;
        {
            let record = MigrationRecord::open(&store).unwrap();
            let cache = ObjectCache::open(&store).unwrap();
            let git = |id: &str| gix::ObjectId::from_hex(id.as_bytes()).unwrap();
            for (kind, old, new) in [
                (MapKind::Commit, &now.commit_id, &after.commit_id),
                (MapKind::Tree, &now.tree_id, &after.tree_id),
            ] {
                let old = git(old);
                let row = record.get(kind, old.as_bytes()).unwrap().expect("recorded");
                assert_eq!(&row.reef_id.hex(), new);
                assert!(!row.checked);
                assert!(
                    cache
                        .git_map()
                        .to_reef(kind, old.as_bytes())
                        .unwrap()
                        .is_none()
                );
                record
                    .put(&[Converted {
                        checked: true,
                        ..row
                    }])
                    .unwrap();
            }
        }
        let evaluation = evaluate(client, repo, &x.change_id).await;
        assert_eq!(
            evaluation.decision(),
            PolicyDecision::Block,
            "{evaluation:#?}"
        );
        assert!(
            evaluation
                .rules
                .iter()
                .all(|rule| rule.transferred.is_empty()),
            "{evaluation:#?}"
        );
        client
            .get_change(v1::GetChangeRequest {
                repo: repo.to_owned(),
                revision: now.commit_id.clone(),
                ..v1::GetChangeRequest::default()
            })
            .await
            .expect_err("a recorded pair resolves nothing");
        fixture.daemon.stop().await;
    }
}

mod record {
    use super::*;

    /// The migrator's record is kept: a backup copies it, a restore brings it back, and
    /// rebuilding the object index leaves it.
    #[tokio::test(flavor = "multi_thread")]
    async fn survives_backup_restore_and_index_rebuild() {
        let daemon = TestDaemon::start().await;
        let root = daemon.tmp.path().join("reef-repo");
        let at = root.clone();
        tokio::task::spawn_blocking(move || {
            init_synthetic_repo_on(&at, Preset::Small, TestBackend::Reef);
        })
        .await
        .unwrap();
        let repo = daemon
            .client
            .register_repository(&root, IfNotJj::Fail)
            .await
            .unwrap()
            .repository
            .unwrap();
        let store = root.join(".jj/repo/store/reef");
        // A blob's encoding: its kind byte, then its content.
        let saved = ObjectCache::open(&store)
            .unwrap()
            .insert(&[1, b'x'], false)
            .unwrap();
        let row = Converted {
            kind: MapKind::Commit,
            git_id: vec![7; 20],
            reef_id: saved,
            checked: false,
        };
        MigrationRecord::open(&store)
            .unwrap()
            .put(std::slice::from_ref(&row))
            .unwrap();
        let kept = |store: &Path| {
            MigrationRecord::open(store)
                .unwrap()
                .get(row.kind, &row.git_id)
                .unwrap()
        };

        let dest = daemon.tmp.path().join("backup");
        let mut stream = daemon.client.backup(&dest, &repo.id).await.unwrap();
        while stream.message().await.unwrap().is_some() {}
        let stopped = daemon.stop_keeping().await;
        std::fs::remove_dir_all(root.join(".jj/repo")).unwrap();
        let options = RestoreOptions {
            into: stopped.config.paths.state_dir.clone(),
            repo: None,
            root: None,
            force: true,
            lease: stopped.config.file.lease.clone(),
            settings: test_settings(),
        };
        tokio::task::spawn_blocking(move || restore(&dest, &options))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(kept(&store).as_ref(), Some(&row), "restored");

        ObjectCache::rebuild_index(&store).unwrap();
        assert_eq!(kept(&store).as_ref(), Some(&row), "after a rebuild");
        stopped.start().await.stop().await;
    }
}
