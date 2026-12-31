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
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reef_api::v1::IfNotJj;
use reef_api::v1::{
    self, AbandonChangeRequest, AddEvidenceRequest, CreateCommentRequest, CreateIdentityRequest,
    CreateWorkspaceRequest, DescribeChangeRequest, EditFilesRequest, EvaluatePolicyRequest,
    FileEdit, IdentityKind as Kind, LandChangeRequest, LandingOutcome, LifecycleState as State,
    ListChangesRequest, ListEvidenceRequest, MoveWorkspaceRequest, PolicyDecision,
    RebaseChangeRequest, RevertChangeRequest, SignedEvidence, TransitionChangeRequest,
    create_workspace_request, edit_files_request, file_edit, move_workspace_request,
};
use reef_daemon::client::Client;
use reef_daemon::maintenance::restore::{RestoreOptions, restore};
use reef_daemon::testing::{
    TestBackend, TestDaemon, init_synthetic_repo_on, no_automatic_snapshots, test_settings,
};
use reef_evidence::session::Actor;
use reef_evidence::{Behavior, Claim, Outcome as Verdict, SigningKey, TreeDigest};
use reef_lib::jj::migrate::{MigrateOptions, STAGING_DIR, migrate};
use reef_objects::{Commit, Entry, EntryValue, Object, ObjectId, Tree, decode};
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
    signed_for(kind, None, digest, key)
}

fn signed_for(
    kind: &str,
    target: Option<&str>,
    digest: &TreeDigest,
    key: &SigningKey,
) -> SignedEvidence {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let started = UNIX_EPOCH + Duration::from_secs(secs);
    let claim = Claim {
        kind: kind.to_owned(),
        result: Verdict::Pass,
        target: target.map(str::to_owned),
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
async fn migrate_stopped(fixture: Fixture) -> Fixture {
    Box::pin(offline(fixture, |root, state_dir| {
        let cancel = AtomicBool::new(false);
        let options = MigrateOptions {
            min_free_bytes: 0,
            cancel: &cancel,
        };
        pollster::block_on(migrate(root, &test_settings(), options, &mut |_| {})).unwrap();
        std::fs::rename(root.join(".jj/repo"), root.join(".jj/repo.git-backend")).unwrap();
        std::fs::rename(root.join(STAGING_DIR), root.join(".jj/repo")).unwrap();
        rewrite_rows(state_dir, &root.join(".jj/repo/store/reef"));
    }))
    .await
}

/// Runs `work` on the repository's root and the daemon's state directory with the daemon
/// stopped.
async fn offline(
    mut fixture: Fixture,
    work: impl FnOnce(&Path, &Path) + Send + 'static,
) -> Fixture {
    let stopped = fixture.daemon.stop_keeping().await;
    let state_dir = stopped.config.paths.state_dir.clone();
    let root = fixture.root.clone();
    tokio::task::spawn_blocking(move || work(&root, &state_dir))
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

/// A git tree of `root`'s object database, stored in `cache` as a Reef tree.
fn import_tree(cache: &ObjectCache, git: &gix::Repository, id: gix::ObjectId) -> ObjectId {
    let insert = |object: &Object<'_>| {
        let mut encoding = Vec::new();
        object.encode(&mut encoding);
        cache.insert(&encoding, false).unwrap()
    };
    let tree = git.find_tree(id).unwrap();
    let mut entries = Vec::new();
    for entry in tree.iter() {
        let entry = entry.unwrap();
        let name = entry.filename().to_string();
        let value = if entry.mode().is_tree() {
            EntryValue::Tree(import_tree(cache, git, entry.object_id()))
        } else {
            let data = git.find_blob(entry.object_id()).unwrap().data.clone();
            EntryValue::File {
                id: insert(&Object::Blob(&data)),
                executable: entry.mode().is_executable(),
                size: data.len() as u64,
            }
        };
        entries.push((name, value));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    insert(&Object::Tree(Tree {
        entries: entries
            .iter()
            .map(|(name, value)| Entry {
                name,
                value: value.clone(),
                git_mode: None,
            })
            .collect(),
    }))
}

/// Adds, as a visible head, what a peer could send for the conflicted git commit `old`: its
/// origin on an unconflicted commit of the tree git shows.
fn add_shown_copy(root: &Path, old: &str) {
    use jj_lib::repo::Repo as _;

    let store = root.join(".jj/repo/store/reef");
    let cache = ObjectCache::open(&store).unwrap();
    let git = gix::open(root).unwrap();
    let old = gix::ObjectId::from_hex(old.as_bytes()).unwrap();
    let converted = MigrationRecord::open(&store)
        .unwrap()
        .get(MapKind::Commit, old.as_bytes())
        .unwrap()
        .expect("converted");
    let shown = git.find_commit(old).unwrap().tree_id().unwrap().detach();
    let shown = import_tree(&cache, &git, shown);
    let bytes = cache.get(&converted.reef_id).unwrap().unwrap();
    let Ok(Object::Commit(mut commit)) = decode(&bytes) else {
        panic!("no commit");
    };
    assert!(commit.trees.len() > 1, "the converted commit is conflicted");
    commit.trees = vec![shown];
    commit.labels.clear();
    let copy: &Commit<'_> = &commit;
    let mut encoding = Vec::new();
    Object::Commit(copy.clone()).encode(&mut encoding);
    let id = cache.insert(&encoding, false).unwrap();
    cache.flush().unwrap();

    let loader = jj_lib::repo::RepoLoader::init_from_file_system(
        &test_settings(),
        &root.join(".jj/repo"),
        &reef_lib::jj::store_factories(Arc::new(reef_lib::jj::NoSources)),
    )
    .unwrap();
    let repo = pollster::block_on(loader.load_at_head(None)).unwrap();
    let commit = pollster::block_on(
        repo.store()
            .get_commit_async(&jj_lib::backend::CommitId::from_bytes(id.as_bytes())),
    )
    .unwrap();
    let mut tx = repo.start_transaction();
    pollster::block_on(tx.repo_mut().add_head(&commit)).unwrap();
    pollster::block_on(tx.commit("a peer's commit")).unwrap();
}

async fn land(client: &Client, repo: &str, revision: &str) -> Result<v1::Landing, String> {
    client
        .land_change(LandChangeRequest {
            repo: repo.to_owned(),
            revision: revision.to_owned(),
            wait_ms: 60_000,
            actor: v1::TransitionActor::Agent.into(),
            ..LandChangeRequest::default()
        })
        .await
        .map(|response| response.landing.unwrap())
        .map_err(|error| error.to_string())
}

async fn propose(client: &Client, repo: &str, revision: &str) -> Result<(), String> {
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
        .map(drop)
        .map_err(|error| error.to_string())
}

async fn try_get(client: &Client, repo: &str, revision: &str) -> Result<v1::Change, String> {
    client
        .get_change(v1::GetChangeRequest {
            repo: repo.to_owned(),
            revision: revision.to_owned(),
            ..v1::GetChangeRequest::default()
        })
        .await
        .map(|response| response.change.unwrap())
        .map_err(|error| error.to_string())
}

mod peer {
    use super::*;

    /// A conflicted commit's old id names no commit, whatever a peer sends: not to read, to
    /// sign off or to land, also once the real commit is abandoned.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_conflicted_commits_old_id_is_never_a_peers_commit() {
        let fixture = fixture(CHECKS, Trees::Padded).await;
        let (client, repo) = (&fixture.daemon.client, fixture.repo.as_str());
        let ours = commit_on(client, repo, &fixture.main, &[("c.txt", "ours\n")]).await;
        let theirs = commit_on(client, repo, &fixture.main, &[("c.txt", "theirs\n")]).await;
        bookmark(&fixture.root, "main", &ours.commit_id).await;
        let conflicted = client
            .rebase_change(RebaseChangeRequest {
                repo: repo.to_owned(),
                revision: theirs.change_id.clone(),
                onto: "main".to_owned(),
                skip_fetch: true,
                ..RebaseChangeRequest::default()
            })
            .await
            .unwrap()
            .change
            .unwrap();
        assert!(conflicted.conflict, "{conflicted:?}");
        let old = conflicted.commit_id.clone();
        let refused = propose(client, repo, &old).await.unwrap_err();
        assert!(refused.contains("has conflicts"), "{refused}");

        let fixture = migrate_stopped(fixture).await;
        let landed = land(&fixture.daemon.client, &fixture.repo, &old).await;
        assert!(landed.is_err(), "{landed:#?}");
        let old_id = old.clone();
        let peer = offline(fixture, move |root, _| add_shown_copy(root, &old_id));
        let fixture = Box::pin(peer).await;
        let (client, repo) = (&fixture.daemon.client, fixture.repo.as_str());
        let found = try_get(client, repo, &old).await;
        assert!(found.is_err(), "{found:#?}");
        let listed = client
            .list_changes_limited(
                ListChangesRequest {
                    repo: repo.to_owned(),
                    revset: "all()".to_owned(),
                    skip_snapshot: true,
                    ..ListChangesRequest::default()
                },
                10,
            )
            .await
            .unwrap()
            .items;
        let ours_now: Vec<&v1::Change> = listed
            .iter()
            .filter_map(|entry| entry.change.as_ref())
            .filter(|change| change.change_id == conflicted.change_id)
            .collect();
        let real = ours_now
            .iter()
            .find(|change| change.conflict)
            .expect("the converted commit");
        let copy = ours_now
            .iter()
            .find(|change| !change.conflict)
            .expect("the peer's commit");
        // Alice signs off the tree git showed them, naming the old id.
        let key = client
            .issue_session_key("alice", Actor::Human, None, "")
            .await
            .unwrap()
            .signing_key;
        let digest = TreeDigest::reef(&copy.tree_id).unwrap();
        let signoff = signed("signoff", &digest, &key);
        let added = client
            .add_evidence(AddEvidenceRequest {
                repo: repo.to_owned(),
                workspace: String::new(),
                envelope: signoff.envelope,
                public_key: signoff.public_key,
                revision: old.clone(),
            })
            .await;
        assert!(added.is_err(), "{added:#?}");
        let proposed = propose(client, repo, &old).await;
        assert!(proposed.is_err(), "{proposed:#?}");
        client
            .abandon_change(AbandonChangeRequest {
                repo: repo.to_owned(),
                revision: real.commit_id.clone(),
                ..AbandonChangeRequest::default()
            })
            .await
            .unwrap();
        let found = try_get(client, repo, &old).await;
        assert!(found.is_err(), "{found:#?}");
        let proposed = propose(client, repo, &old).await;
        assert!(proposed.is_err(), "{proposed:#?}");
        let main = get_change(client, repo, "main").await.commit_id;
        let landed = land(client, repo, &old).await;
        assert!(landed.is_err(), "{landed:#?}");
        assert_eq!(get_change(client, repo, "main").await.commit_id, main);
        fixture.daemon.stop().await;
    }
}

mod mark {
    use super::*;

    const OPEN: &str = "version = 1\n\n[owners]\nidentities = [\"alice\"]\n";

    /// Every write that takes a revision says when it was an old id, so whoever saved it
    /// learns that it is one.
    #[tokio::test(flavor = "multi_thread")]
    #[expect(clippy::too_many_lines, reason = "one write of each kind, in a row")]
    async fn every_write_says_the_id_was_old() {
        let fixture = fixture(OPEN, Trees::Padded).await;
        let (client, repo) = (&fixture.daemon.client, fixture.repo.as_str());
        let mut old = Vec::new();
        for n in 0..11 {
            let file = format!("f{n}.txt");
            let change = commit_on(client, repo, &fixture.main, &[(file.as_str(), "x\n")]).await;
            old.push(change);
        }
        transition(client, repo, &old[7].commit_id).await;
        // A commit to revert, landed before the migration.
        transition(client, repo, &old[9].change_id).await;
        let landed = land(client, repo, &old[9].change_id).await.unwrap();
        assert_eq!(landed.outcome(), LandingOutcome::Landed, "{landed:#?}");
        let landed = landed.changes[0].landed_commit_id.clone();
        let main = fixture.main.clone();

        let fixture = migrate_stopped(fixture).await;
        let (base, repo) = (&fixture.daemon.client, fixture.repo.clone());
        let held_workspace = base
            .create_workspace(CreateWorkspaceRequest {
                repo: repo.clone(),
                owner: "test".to_owned(),
                ..CreateWorkspaceRequest::default()
            })
            .await
            .unwrap()
            .workspace
            .unwrap()
            .id;
        let mut silent = Vec::new();
        macro_rules! write {
            ($name:literal, |$client:ident| $call:expr) => {{
                let noted = Arc::new(AtomicBool::new(false));
                let $client = base.clone().noting_git_ids(Arc::clone(&noted));
                if let Err(error) = $call.await {
                    silent.push(format!("{}: failed: {error}", $name));
                } else if !noted.load(Ordering::Relaxed) {
                    silent.push($name.to_owned());
                }
            }};
        }
        let repo = || repo.clone();
        write!("describe", |c| c.describe_change(DescribeChangeRequest {
            repo: repo(),
            revision: old[0].commit_id.clone(),
            description: "d".to_owned(),
            ..DescribeChangeRequest::default()
        }));
        write!("abandon", |c| c.abandon_change(AbandonChangeRequest {
            repo: repo(),
            revision: old[1].commit_id.clone(),
            ..AbandonChangeRequest::default()
        }));
        write!("propose", |c| c.transition_change(
            TransitionChangeRequest {
                repo: repo(),
                revision: old[2].commit_id.clone(),
                to: State::Proposed.into(),
                destination: "main".to_owned(),
                actor: v1::TransitionActor::Agent.into(),
                ..TransitionChangeRequest::default()
            }
        ));
        write!("comment", |c| c.create_comment(CreateCommentRequest {
            repo: repo(),
            revision: old[3].commit_id.clone(),
            text: "a note".to_owned(),
            kind: v1::CommentKind::Note.into(),
            ..CreateCommentRequest::default()
        }));
        write!("rebase revision", |c| c.rebase_change(
            RebaseChangeRequest {
                repo: repo(),
                revision: old[4].commit_id.clone(),
                onto: "main".to_owned(),
                skip_fetch: true,
                ..RebaseChangeRequest::default()
            }
        ));
        write!("rebase onto", |c| c.rebase_change(RebaseChangeRequest {
            repo: repo(),
            revision: old[5].change_id.clone(),
            onto: main.clone(),
            skip_fetch: true,
            ..RebaseChangeRequest::default()
        }));
        write!("workspace create --change", |c| c.create_workspace(
            CreateWorkspaceRequest {
                repo: repo(),
                owner: "test".to_owned(),
                start: Some(create_workspace_request::Start::Change(
                    old[6].commit_id.clone()
                )),
                ..CreateWorkspaceRequest::default()
            }
        ));
        write!("workspace create --new-on", |c| c.create_workspace(
            CreateWorkspaceRequest {
                repo: repo(),
                owner: "test".to_owned(),
                start: Some(create_workspace_request::Start::NewOn(main.clone())),
                ..CreateWorkspaceRequest::default()
            }
        ));
        write!("workspace move --change", |c| c.move_workspace(
            MoveWorkspaceRequest {
                repo: repo(),
                workspace: held_workspace.clone(),
                target: Some(move_workspace_request::Target::Change(
                    old[8].commit_id.clone()
                )),
                ..MoveWorkspaceRequest::default()
            }
        ));
        write!("workspace move --new-on", |c| c.move_workspace(
            MoveWorkspaceRequest {
                repo: repo(),
                workspace: held_workspace.clone(),
                target: Some(move_workspace_request::Target::NewOn(main.clone())),
                ..MoveWorkspaceRequest::default()
            }
        ));
        write!("edit", |c| c.edit_files(EditFilesRequest {
            repo: repo(),
            target: Some(edit_files_request::Target::NewOn(main.clone())),
            edits: edits(&[("e.txt", "e\n")]),
            ..EditFilesRequest::default()
        }));
        write!("land", |c| c.land_change(LandChangeRequest {
            repo: repo(),
            revision: old[7].commit_id.clone(),
            wait_ms: 60_000,
            actor: v1::TransitionActor::Agent.into(),
            ..LandChangeRequest::default()
        }));
        let at = get_change(base, &repo(), &old[10].change_id).await;
        let key = base
            .issue_session_key("alice", Actor::Executor, None, "")
            .await
            .unwrap()
            .signing_key;
        let lint = signed("lint", &TreeDigest::reef(&at.tree_id).unwrap(), &key);
        write!("evidence add", |c| c.add_evidence(AddEvidenceRequest {
            repo: repo(),
            workspace: String::new(),
            envelope: lint.envelope.clone(),
            public_key: lint.public_key.clone(),
            revision: old[10].commit_id.clone(),
        }));
        let head = get_change(base, &repo(), "main").await.commit_id;
        write!("revert", |c| c.revert_change(RevertChangeRequest {
            repo: repo(),
            destination: "main".to_owned(),
            expected_destination_commit: head.clone(),
            commits: vec![landed.clone()],
            ..RevertChangeRequest::default()
        }));
        assert!(silent.is_empty(), "{silent:#?}");
        fixture.daemon.stop().await;
    }
}

mod pairs {
    use super::*;

    /// Evidence about a git tree can only name a tree that has no pair yet. When each of a
    /// repository's `gitTree` ids has one, a new tree is left alone.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_tree_gets_no_pair_when_no_evidence_can_name_it() {
        let fixture = fixture(CHECKS, Trees::Padded).await;
        let (client, repo) = (&fixture.daemon.client, fixture.repo.as_str());
        let change = commit_on(client, repo, &fixture.main, &[("a.txt", "a\n")]).await;
        review(client, repo, &change).await;

        let fixture = migrate_stopped(fixture).await;
        let (client, repo) = (&fixture.daemon.client, fixture.repo.as_str());
        let after = get_change(client, repo, &change.change_id).await;
        let new = commit_on(client, repo, &after.commit_id, &[("new.txt", "new\n")]).await;
        evaluate(client, repo, &new.commit_id).await;
        let cache = ObjectCache::open(&fixture.root.join(".jj/repo/store/reef")).unwrap();
        let tree = reef_tree(&new.tree_id);
        let paired = cache.git_map().to_git(MapKind::Tree, &tree).unwrap();
        assert!(paired.is_empty(), "{paired:?}");
        fixture.daemon.stop().await;
    }

    fn reef_tree(hex: &str) -> ObjectId {
        use jj_lib::object_id::ObjectId as _;
        let id = jj_lib::backend::TreeId::try_from_hex(hex).unwrap();
        ObjectId::from_bytes(id.as_bytes()).unwrap()
    }
}

mod reads {
    use super::*;

    const BEHAVIOR: &str = r#"
version = 1

[owners]
identities = ["alice"]

[attestors.local]
identities = ["alice"]
actors = ["executor"]

[[require]]
name = "behavior"
kinds = ["behavioral-diff"]
attestors = ["local"]
"#;

    const TARGETS: &str = r#"
version = 1

[owners]
identities = ["alice"]

[attestors.ci]
identities = ["alice"]
actors = ["executor"]

[targets]
test = ["crates/*/Cargo.toml"]

[[require]]
name = "checks"
kinds = ["test"]
attestors = ["ci"]

[[transfer]]
name = "unaffected-crates"
from = "unaffected"
kinds = ["test"]

[transfer.uses]
"crates/*" = []
"#;

    /// Three crates that use nothing of each other. A change outside them would ask for every
    /// check again, so every change here is inside one.
    const CRATES: [(&str, &str); 6] = [
        ("crates/a/Cargo.toml", "[package]\nname = \"a\"\n"),
        ("crates/a/src/lib.rs", "pub fn a() -> u8 { 1 }\n"),
        ("crates/b/Cargo.toml", "[package]\nname = \"b\"\n"),
        ("crates/b/src/lib.rs", "pub fn b() -> u8 { 2 }\n"),
        ("crates/c/Cargo.toml", "[package]\nname = \"c\"\n"),
        ("crates/c/src/lib.rs", "pub fn c() -> u8 { 3 }\n"),
    ];

    async fn executor_key(client: &Client) -> SigningKey {
        client
            .issue_session_key("alice", Actor::Executor, None, "")
            .await
            .unwrap()
            .signing_key
    }

    async fn add(client: &Client, repo: &str, signed: SignedEvidence) {
        client
            .add_evidence(AddEvidenceRequest {
                repo: repo.to_owned(),
                workspace: String::new(),
                envelope: signed.envelope,
                public_key: signed.public_key,
                revision: String::new(),
            })
            .await
            .unwrap();
    }

    async fn pass_targets(
        client: &Client,
        repo: &str,
        tree: &str,
        targets: &[&str],
        key: &SigningKey,
    ) {
        for target in targets {
            let digest = TreeDigest::git(tree).unwrap();
            add(client, repo, signed_for("test", Some(target), &digest, key)).await;
        }
    }

    const ALL: [&str; 3] = ["crates/a", "crates/b", "crates/c"];

    /// A fixture whose `main` holds three crates with a passing test each.
    async fn crates(key: &mut Option<SigningKey>) -> (Fixture, v1::Change) {
        let fixture = fixture(TARGETS, Trees::Padded).await;
        let (client, repo) = (&fixture.daemon.client, fixture.repo.as_str());
        let base = commit_on(client, repo, &fixture.main, &CRATES).await;
        bookmark(&fixture.root, "main", &base.commit_id).await;
        let signer = executor_key(client).await;
        pass_targets(client, repo, &base.tree_id, &ALL, &signer).await;
        *key = Some(signer);
        (fixture, base)
    }

    fn reused_from(evaluation: &v1::PolicyEvaluation) -> Vec<&str> {
        evaluation
            .rules
            .iter()
            .flat_map(|rule| &rule.transferred)
            .map(|pair| pair.relation.as_str())
            .collect()
    }

    /// A change's earlier versions are history and keep git ids; their evidence is keyed by
    /// git trees. Both translate for the pass to be reused.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_earlier_versions_pass_is_still_reused() {
        let mut key = None;
        let (fixture, base) = crates(&mut key).await;
        let key = key.unwrap();
        let (client, repo) = (&fixture.daemon.client, fixture.repo.as_str());
        let x = commit_on(
            client,
            repo,
            &base.commit_id,
            &[("crates/a/src/lib.rs", "pub fn a() -> u8 { 4 }\n")],
        )
        .await;
        transition(client, repo, &x.change_id).await;
        pass_targets(client, repo, &x.tree_id, &ALL, &key).await;
        let moved = commit_on(
            client,
            repo,
            &base.commit_id,
            &[("crates/b/src/lib.rs", "pub fn b() -> u8 { 5 }\n")],
        )
        .await;
        pass_targets(client, repo, &moved.tree_id, &["crates/b"], &key).await;
        bookmark(&fixture.root, "main", &moved.commit_id).await;
        client
            .rebase_change(RebaseChangeRequest {
                repo: repo.to_owned(),
                revision: x.change_id.clone(),
                onto: "main".to_owned(),
                skip_fetch: true,
                ..RebaseChangeRequest::default()
            })
            .await
            .unwrap();
        transition(client, repo, &x.change_id).await;
        let before = evaluate(client, repo, &x.change_id).await;
        assert_eq!(before.decision(), PolicyDecision::Allow, "{before:#?}");
        assert!(reused_from(&before).contains(&"version"), "{before:#?}");

        let fixture = migrate_stopped(fixture).await;
        let after = evaluate(&fixture.daemon.client, &fixture.repo, &x.change_id).await;
        assert_eq!(after.decision(), PolicyDecision::Allow, "{after:#?}");
        assert!(reused_from(&after).contains(&"version"), "{after:#?}");
        fixture.daemon.stop().await;
    }

    /// The destination's landed heads are offered from the landing ledger, which keeps git
    /// ids.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_landed_heads_pass_is_still_reused() {
        let mut key = None;
        let (fixture, base) = crates(&mut key).await;
        let key = key.unwrap();
        let (client, repo) = (&fixture.daemon.client, fixture.repo.as_str());
        let landed = |change: v1::Change| async move {
            transition(client, repo, &change.change_id).await;
            let landing = land(client, repo, &change.change_id).await.unwrap();
            assert_eq!(landing.outcome(), LandingOutcome::Landed, "{landing:#?}");
            landing.changes[0].clone()
        };
        let edit_c = |on: String, n: u8| async move {
            let text = format!("pub fn c() -> u8 {{ {n} }}\n");
            let files = [("crates/c/src/lib.rs", text.as_str())];
            commit_on(client, repo, &on, &files).await
        };
        let one = edit_c(base.commit_id.clone(), 4).await;
        pass_targets(client, repo, &one.tree_id, &["crates/c"], &key).await;
        let one = landed(one).await;
        // What no other tree but this landed head has.
        let held = ["crates/a", "crates/b"];
        pass_targets(client, repo, &one.landed_tree_id, &held, &key).await;
        let two = edit_c(one.landed_commit_id.clone(), 5).await;
        pass_targets(client, repo, &two.tree_id, &["crates/c"], &key).await;
        let two = landed(two).await;
        let three = commit_on(
            client,
            repo,
            &two.landed_commit_id,
            &[("crates/a/src/lib.rs", "pub fn a() -> u8 { 6 }\n")],
        )
        .await;
        pass_targets(client, repo, &three.tree_id, &["crates/a"], &key).await;
        transition(client, repo, &three.change_id).await;

        let fixture = migrate_stopped(fixture).await;
        let landing = land(&fixture.daemon.client, &fixture.repo, &three.change_id)
            .await
            .unwrap();
        assert_eq!(landing.outcome(), LandingOutcome::Landed, "{landing:#?}");
        let evaluation = landing.changes[0].evaluation.as_ref().unwrap();
        assert!(
            reused_from(evaluation).contains(&"destination"),
            "{evaluation:#?}"
        );
        fixture.daemon.stop().await;
    }

    /// A behavioral diff names its base by the git tree it was run against.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_old_behavioral_base_is_still_the_base() {
        let fixture = fixture(BEHAVIOR, Trees::Padded).await;
        let (client, repo) = (&fixture.daemon.client, fixture.repo.as_str());
        let main = get_change(client, repo, &fixture.main).await;
        let change = commit_on(client, repo, &fixture.main, &[("a.txt", "a\n")]).await;
        let behavior = Behavior {
            base_tree: main.tree_id.clone(),
            tests: 1,
            base_tests: 1,
            newly_failing: 0,
            newly_passing: 0,
            newly_skipped: 0,
            added: 0,
            removed: 0,
            unchanged: 1,
            changes: Vec::new(),
            changes_total: 0,
            unknown: std::collections::BTreeMap::new(),
        };
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let started = UNIX_EPOCH + Duration::from_secs(secs);
        let claim = Claim {
            kind: reef_evidence::BEHAVIORAL_DIFF.to_owned(),
            result: Verdict::Pass,
            target: None,
            started_on: started,
            finished_on: started + Duration::from_secs(1),
            artifacts: Vec::new(),
            annotations: Map::new(),
        };
        let digest = TreeDigest::git(&change.tree_id).unwrap();
        let mut statement = serde_json::to_value(claim.statement(&digest).unwrap()).unwrap();
        statement["predicate"]["behavior"] = serde_json::to_value(&behavior).unwrap();
        let key = executor_key(client).await;
        let envelope = key
            .sign(
                reef_evidence::PAYLOAD_TYPE,
                &serde_json::to_vec(&statement).unwrap(),
            )
            .to_bytes();
        let signed = SignedEvidence {
            envelope,
            public_key: key.public_key().spki().to_vec(),
        };
        add(client, repo, signed).await;
        let before = evaluate(client, repo, &change.commit_id).await;
        assert_eq!(before.decision(), PolicyDecision::Allow, "{before:#?}");

        let fixture = migrate_stopped(fixture).await;
        let after = evaluate(&fixture.daemon.client, &fixture.repo, &change.commit_id).await;
        assert_eq!(after.decision(), PolicyDecision::Allow, "{after:#?}");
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
