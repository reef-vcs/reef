//! The landing service, local (R3.13, the brief's tests 3 to 15): landing a
//! proposal with trusted evidence; refusing untrusted evidence with every
//! object's reason; the policy from the destination; rebases, overlaps and
//! conflicts; parents and destinations; workspaces on the landed commit;
//! pins; undo; and the gate's request errors.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use reef_api::v1::landing_service_server::LandingService as _;
use reef_api::v1::{
    self, AddEvidenceRequest, CreateIdentityRequest, CreateWorkspaceRequest, EditFilesRequest,
    FileEdit, GetChangeRequest, GetLandingRequest, IdentityKind as Kind, LandChangeRequest,
    LandingOutcome as Outcome, LandingReason as Reason, LifecycleState as State,
    ListLandingsRequest, ListTransitionsRequest, OperationKind, PolicyDecision, TransitionCause,
    TransitionChangeRequest, UndoOperationRequest, edit_files_request, file_edit,
};
use reef_daemon::client::remote::{RemoteTarget, RemoteUrl, Token};
use reef_daemon::client::{Client, ClientError};
use reef_daemon::service::landing::LandingHandler;
use reef_daemon::testing::{
    SyntheticRepo, TestBackend, TestDaemon, hold_landing_enqueue, landing_enqueue_reached,
    no_automatic_snapshots, test_settings,
};
use reef_evidence::session::Actor;
use reef_evidence::{Claim, Outcome as Result_, SigningKey, TreeDigest};
use reef_testing::synth::Preset;
use serde_json::Map;
use tonic::Code;

const OWNER: &str = "tester@host";

/// `main`'s policy: `test` from alice's executor keys.
const POLICY: &str = r#"
version = 1

[owners]
identities = ["alice"]

[attestors.local]
identities = ["alice"]
actors = ["executor"]

[[require]]
name = "tests"
kinds = ["test"]
attestors = ["local"]

# These tests judge submitted trees, as R3.13 landed; batches test theirs
# in tests/batch.rs (R3.14).
[landing]
checks = "proposal"
"#;

/// A policy that allows everything but a rebase over shared paths.
const OPEN: &str = r#"
version = 1

[owners]
identities = ["alice"]

[[rule]]
name = "disjoint"
expr = 'landing.overlap_total == 0'
message = "touches nothing the destination changed"
"#;

/// The landing suite runs on both object backends (R4.03 PR 8): evidence on
/// a Reef-backend repository names `reefTree`, never a mislabeled gitTree.
async fn fixture_on(backend: TestBackend) -> (TestDaemon, SyntheticRepo) {
    let (daemon, repo) = TestDaemon::with_synthetic_repo_and_on(backend, Preset::Small, |config| {
        no_automatic_snapshots(config);
        config.file.history.enabled = false;
    })
    .await;
    daemon.handle.state().manager.scheduler().pause_watcher();
    (daemon, repo)
}

fn reason(error: &ClientError) -> (Code, String) {
    match error {
        ClientError::Rpc { status, reason, .. } => (status.code(), reason.clone()),
        other => panic!("{other:?}"),
    }
}

async fn change_at(client: &Client, repo: &str, revision: &str) -> v1::Change {
    client
        .get_change(GetChangeRequest {
            repo: repo.to_owned(),
            revision: revision.to_owned(),
            skip_snapshot: true,
            ..GetChangeRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap()
}

/// A new commit on `on` writing each of `files`, outside any workspace.
async fn commit_on(client: &Client, repo: &str, on: &str, files: &[(&str, &str)]) -> v1::Change {
    client
        .edit_files(EditFilesRequest {
            repo: repo.to_owned(),
            target: Some(edit_files_request::Target::NewOn(on.to_owned())),
            edits: files
                .iter()
                .map(|(path, text)| FileEdit {
                    path: (*path).to_owned(),
                    action: Some(file_edit::Action::Content(text.as_bytes().to_vec())),
                    executable: None,
                })
                .collect(),
            ..EditFilesRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap()
}

/// Sets (or, with `None`, deletes) a local bookmark from outside the
/// daemon, as `jj bookmark set` would.
fn set_bookmark(root: &Path, name: &str, commit: Option<&str>) {
    use jj_lib::backend::CommitId;
    use jj_lib::default_backend_factories::default_working_copy_factories;
    use jj_lib::op_store::RefTarget;
    use jj_lib::ref_name::RefName;
    let settings = test_settings();
    let workspace = jj_lib::default_backend_factories::default_workspace_loader_factory()
        .create(root)
        .unwrap()
        .load(
            &settings,
            &reef_lib::jj::store_factories(Arc::new(reef_lib::jj::NoSources)),
            &default_working_copy_factories(),
        )
        .unwrap();
    let repo = pollster::block_on(workspace.repo_loader().load_at_head(None)).unwrap();
    let mut tx = repo.start_transaction();
    let target = match commit {
        Some(commit) => RefTarget::normal(CommitId::try_from_hex(commit).unwrap()),
        None => RefTarget::absent(),
    };
    tx.repo_mut()
        .set_local_bookmark_target(RefName::new(name), target);
    pollster::block_on(tx.commit("bookmark set")).unwrap();
}

async fn bookmark(repo: &SyntheticRepo, name: &str, commit: Option<&str>) {
    let (root, name, commit) = (
        repo.root.clone(),
        name.to_owned(),
        commit.map(str::to_owned),
    );
    tokio::task::spawn_blocking(move || set_bookmark(&root, &name, commit.as_deref()))
        .await
        .unwrap();
}

/// The commit `name` points at, read through the daemon.
async fn head_of(client: &Client, repo: &str, name: &str) -> String {
    change_at(client, repo, name).await.commit_id
}

fn claim(kind: &str) -> Claim {
    let at = |seconds| UNIX_EPOCH + Duration::from_secs(seconds);
    Claim {
        kind: kind.to_owned(),
        result: Result_::Pass,
        target: None,
        started_on: at(1_793_872_800),
        finished_on: at(1_793_872_872),
        artifacts: Vec::new(),
        annotations: Map::new(),
    }
}

/// Adds `test` evidence about `tree` on `backend`, signed by `key`.
async fn add(
    client: &Client,
    repo: &str,
    tree: &str,
    key: &SigningKey,
    backend: TestBackend,
) -> v1::Evidence {
    let digest = match backend {
        TestBackend::Git => TreeDigest::git(tree).unwrap(),
        TestBackend::Reef => TreeDigest::reef(tree).unwrap(),
    };
    let envelope = claim("test").sign(&digest, key).unwrap().to_bytes();
    let evidence = client
        .add_evidence(AddEvidenceRequest {
            repo: repo.to_owned(),
            workspace: String::new(),
            envelope,
            public_key: key.public_key().spki().to_vec(),
            revision: String::new(),
        })
        .await
        .unwrap()
        .evidence
        .unwrap();
    let key_name = match backend {
        TestBackend::Git => "gitTree",
        TestBackend::Reef => "reefTree",
    };
    assert_eq!(
        evidence.tree_digest, key_name,
        "every evidence row names the backend's digest key"
    );
    evidence
}

/// Alice's executor key: what [`POLICY`] trusts.
async fn trusted_key(client: &Client) -> SigningKey {
    client
        .issue_session_key("alice", Actor::Executor, None, "")
        .await
        .unwrap()
        .signing_key
}

async fn propose(client: &Client, repo: &str, revision: &str, to: &str) {
    client
        .transition_change(TransitionChangeRequest {
            repo: repo.to_owned(),
            revision: revision.to_owned(),
            to: State::Proposed.into(),
            destination: to.to_owned(),
            ..TransitionChangeRequest::default()
        })
        .await
        .unwrap();
}

fn land(repo: &str, revision: &str) -> LandChangeRequest {
    LandChangeRequest {
        repo: repo.to_owned(),
        revision: revision.to_owned(),
        wait_ms: 60_000,
        ..LandChangeRequest::default()
    }
}

async fn landed(client: &Client, request: LandChangeRequest) -> v1::LandChangeResponse {
    client.land_change(request).await.unwrap()
}

/// `main` with `policy` on a base commit, and a change on it.
struct Setup {
    main: v1::Change,
    change: v1::Change,
}

async fn setup(daemon: &TestDaemon, repo: &SyntheticRepo, policy: &str) -> Setup {
    let client = &daemon.client;
    client
        .create_identity(CreateIdentityRequest {
            name: "alice".to_owned(),
            kind: Kind::Person.into(),
            ..CreateIdentityRequest::default()
        })
        .await
        .unwrap();
    let base = commit_on(client, &repo.id, "root()", &[("README.md", "base\n")]).await;
    let main = commit_on(
        client,
        &repo.id,
        &base.commit_id,
        &[("reef-policy.toml", policy)],
    )
    .await;
    bookmark(repo, "main", Some(&main.commit_id)).await;
    let change = commit_on(client, &repo.id, &main.commit_id, &[("a.txt", "a\n")]).await;
    Setup { main, change }
}

// 3. Exit criterion 1.
#[tokio::test(flavor = "multi_thread")]
#[expect(clippy::too_many_lines, reason = "one landing through every read")]
async fn lands_with_trusted_evidence() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let client = &daemon.client;
        let Setup { main, change } = setup(&daemon, &repo, POLICY).await;
        propose(client, &repo.id, &change.commit_id, "").await;
        let key = trusted_key(client).await;
        let evidence = add(client, &repo.id, &change.tree_id, &key, backend).await;

        let response = landed(client, land(&repo.id, &change.commit_id)).await;
        let landing = response.landing.clone().unwrap();
        assert_eq!(landing.outcome(), Outcome::Landed, "{landing:#?}");
        assert_eq!(landing.destination, "main");
        assert_eq!(landing.destination_before, main.commit_id);
        let first = &landing.changes[0];
        assert!(!first.rebased, "a fast-forward");
        assert_eq!(first.landed_commit_id, change.commit_id);
        assert_eq!(landing.destination_after, change.commit_id);
        assert_eq!(
            first.pinned_evidence_ids,
            std::slice::from_ref(&evidence.evidence_id)
        );
        let evaluation = first.evaluation.as_ref().unwrap();
        assert_eq!(evaluation.decision(), PolicyDecision::Allow);
        assert_eq!(
            evaluation.source.as_ref().unwrap().commit_id,
            main.commit_id
        );
        assert_eq!(head_of(client, &repo.id, "main").await, change.commit_id);

        // The enqueue and the land, as transitions with cause LANDING; the land
        // in the operation that moved main.
        let enqueue = response.enqueue.unwrap();
        assert_eq!(enqueue.kind(), OperationKind::Transition);
        let operation = response.operation.unwrap();
        assert_eq!(operation.kind(), OperationKind::Land);
        assert_eq!(operation.landing_id, landing.id);
        assert_eq!(operation.transitions.len(), 1);
        assert_eq!(operation.transitions[0].to(), State::Landed);
        assert_eq!(operation.transitions[0].commit_id, change.commit_id);
        let transitions = client
            .list_transitions(
                ListTransitionsRequest {
                    repo: repo.id.clone(),
                    changes: vec![change.change_id.clone()],
                    ..ListTransitionsRequest::default()
                },
                0,
            )
            .await
            .unwrap()
            .items;
        let causes: Vec<(State, TransitionCause)> = transitions
            .iter()
            .map(|transition| (transition.to(), transition.cause()))
            .collect();
        assert_eq!(
            causes,
            [
                (State::Landed, TransitionCause::Landing),
                (State::Queued, TransitionCause::Landing),
                (State::Proposed, TransitionCause::Request),
            ]
        );
        let after = change_at(client, &repo.id, &change.commit_id).await;
        assert_eq!(after.lifecycle.unwrap().state(), State::Landed);

        // Read back, with the policy bytes.
        let got = client
            .get_landing(GetLandingRequest {
                repo: repo.id.clone(),
                change: change.change_id.clone(),
                include_policy: true,
                ..GetLandingRequest::default()
            })
            .await
            .unwrap();
        assert_eq!(got.landing.unwrap().id, landing.id);
        assert_eq!(got.policy, POLICY);
        let listed = client
            .list_landings(
                ListLandingsRequest {
                    repo: repo.id.clone(),
                    outcomes: vec![Outcome::Landed.into()],
                    ..ListLandingsRequest::default()
                },
                0,
            )
            .await
            .unwrap()
            .items;
        assert_eq!(listed.len(), 1);
        assert_eq!(
            listed[0].changes[0]
                .evaluation
                .as_ref()
                .unwrap()
                .rules
                .len(),
            0,
            "a listing leaves the rules out"
        );

        // Landing it again: it is landed.
        let again = client
            .land_change(land(&repo.id, &change.commit_id))
            .await
            .unwrap_err();
        assert_eq!(
            reason(&again),
            (Code::FailedPrecondition, "NOT_PROPOSED".to_owned())
        );

        // Undo refuses the enqueue and the land.
        for op in [enqueue.id, operation.id] {
            let error = client
                .undo_operation(UndoOperationRequest {
                    repo: repo.id.clone(),
                    operation_id: op,
                    ..UndoOperationRequest::default()
                })
                .await
                .unwrap_err();
            assert_eq!(reason(&error).1, "OPERATION_NOT_UNDOABLE", "{error:?}");
        }
        daemon.stop().await;
    }
}

// 4. Exit criterion 2.
#[tokio::test(flavor = "multi_thread")]
async fn refuses_untrusted_evidence() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let client = &daemon.client;
        let Setup { main, change } = setup(&daemon, &repo, POLICY).await;
        propose(client, &repo.id, &change.commit_id, "").await;
        let agent = client
            .issue_session_key("", Actor::Agent, None, "")
            .await
            .unwrap()
            .signing_key;
        let bare = SigningKey::from_seed(&[9; 32]).unwrap();
        let from_agent = add(client, &repo.id, &change.tree_id, &agent, backend).await;
        let unbound = add(client, &repo.id, &change.tree_id, &bare, backend).await;

        let blocked = landed(client, land(&repo.id, &change.commit_id))
            .await
            .landing
            .unwrap();
        assert_eq!(blocked.outcome(), Outcome::Blocked);
        assert_eq!(blocked.reason(), Reason::Policy);
        let evaluation = blocked.changes[0].evaluation.as_ref().unwrap();
        assert_eq!(evaluation.decision(), PolicyDecision::Block);
        let tests = evaluation
            .rules
            .iter()
            .find(|rule| rule.name == "tests")
            .unwrap();
        let rejected: Vec<(&str, &str)> = tests.missing[0]
            .rejected
            .iter()
            .map(|r| (r.evidence_id.as_str(), r.why.as_str()))
            .collect();
        assert!(
            rejected.contains(&(from_agent.evidence_id.as_str(), "untrusted")),
            "{rejected:?}"
        );
        assert!(
            rejected.contains(&(unbound.evidence_id.as_str(), "key_unbound")),
            "{rejected:?}"
        );
        assert_eq!(tests.missing[0].rejected_total, 2);
        // Nothing queued, nothing moved, the change still proposed.
        assert_eq!(head_of(client, &repo.id, "main").await, main.commit_id);
        let still = change_at(client, &repo.id, &change.commit_id).await;
        assert_eq!(still.lifecycle.unwrap().state(), State::Proposed);

        // A retry with nothing new counts on the same row.
        let retried = landed(client, land(&repo.id, &change.commit_id))
            .await
            .landing
            .unwrap();
        assert_eq!(retried.id, blocked.id);
        assert_eq!(retried.attempts, 2);
        daemon.stop().await;
    }
}

// 7. The policy is the destination's, and none lands nothing.
#[tokio::test(flavor = "multi_thread")]
async fn no_policy_lands_nothing() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let client = &daemon.client;
        let main = commit_on(client, &repo.id, "root()", &[("README.md", "base\n")]).await;
        bookmark(&repo, "main", Some(&main.commit_id)).await;
        // The change brings its own permissive policy: it does not judge
        // itself.
        let change = commit_on(
            client,
            &repo.id,
            &main.commit_id,
            &[("reef-policy.toml", OPEN)],
        )
        .await;
        propose(client, &repo.id, &change.commit_id, "").await;
        let blocked = landed(client, land(&repo.id, &change.commit_id))
            .await
            .landing
            .unwrap();
        assert_eq!(blocked.outcome(), Outcome::Blocked);
        assert_eq!(
            blocked.changes[0].evaluation.as_ref().unwrap().decision(),
            PolicyDecision::NoPolicy
        );
        daemon.stop().await;
    }
}

// 5. Rebases, overlaps and conflicts.
#[tokio::test(flavor = "multi_thread")]
async fn rebases_when_destination_moved() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let client = &daemon.client;
        let Setup { main, change } = setup(&daemon, &repo, OPEN).await;
        propose(client, &repo.id, &change.commit_id, "").await;
        // main moves on with a disjoint change.
        let moved = commit_on(client, &repo.id, &main.commit_id, &[("b.txt", "b\n")]).await;
        bookmark(&repo, "main", Some(&moved.commit_id)).await;

        let landing = landed(client, land(&repo.id, &change.commit_id))
            .await
            .landing
            .unwrap();
        assert_eq!(landing.outcome(), Outcome::Landed, "{landing:#?}");
        let first = &landing.changes[0];
        assert!(first.rebased);
        assert_eq!(first.overlap_total, 0);
        assert_ne!(first.landed_commit_id, change.commit_id);
        let landed_change = change_at(client, &repo.id, "main").await;
        assert_eq!(landed_change.change_id, change.change_id, "same change");
        assert_eq!(
            landed_change.parent_commit_ids,
            std::slice::from_ref(&moved.commit_id)
        );

        // An overlapping clean rebase is blocked by the policy's rule.
        let shared = commit_on(
            client,
            &repo.id,
            &landed_change.commit_id,
            &[("c.txt", "one\ntwo\nthree\n")],
        )
        .await;
        bookmark(&repo, "main", Some(&shared.commit_id)).await;
        let ours = commit_on(
            client,
            &repo.id,
            &shared.commit_id,
            &[("c.txt", "ONE\ntwo\nthree\n")],
        )
        .await;
        let theirs = commit_on(
            client,
            &repo.id,
            &shared.commit_id,
            &[("c.txt", "one\ntwo\nTHREE\n")],
        )
        .await;
        bookmark(&repo, "main", Some(&theirs.commit_id)).await;
        propose(client, &repo.id, &ours.commit_id, "").await;
        let overlap = landed(client, land(&repo.id, &ours.commit_id))
            .await
            .landing
            .unwrap();
        assert_eq!(overlap.outcome(), Outcome::Blocked);
        assert_eq!(overlap.reason(), Reason::Policy);
        assert_eq!(overlap.changes[0].overlap, ["c.txt"]);

        // A conflicting rebase is refused with its paths, and writes nothing.
        let clash = commit_on(
            client,
            &repo.id,
            &shared.commit_id,
            &[("c.txt", "one\nTWO?\nTHREE!\n")],
        )
        .await;
        propose(client, &repo.id, &clash.commit_id, "").await;
        let conflicted = landed(client, land(&repo.id, &clash.commit_id))
            .await
            .landing
            .unwrap();
        assert_eq!(conflicted.outcome(), Outcome::Blocked);
        assert_eq!(conflicted.reason(), Reason::Conflicted);
        assert_eq!(conflicted.changes[0].conflicts, ["c.txt"]);
        assert_eq!(head_of(client, &repo.id, "main").await, theirs.commit_id);
        let untouched = change_at(client, &repo.id, &clash.commit_id).await;
        assert!(!untouched.conflict);
        daemon.stop().await;
    }
}

// 12. Parents, destinations, and the gate's request errors.
#[tokio::test(flavor = "multi_thread")]
async fn gate_refusals() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let client = &daemon.client;
        let Setup { main, change } = setup(&daemon, &repo, OPEN).await;

        // A draft is not proposed.
        let draft = client
            .land_change(land(&repo.id, &change.commit_id))
            .await
            .unwrap_err();
        assert_eq!(
            reason(&draft),
            (Code::FailedPrecondition, "NOT_PROPOSED".to_owned())
        );

        // A change on an unproposed parent lands with its stack (R3.10), so the
        // parent must be proposed: the error names it.
        let child = commit_on(client, &repo.id, &change.commit_id, &[("d.txt", "d\n")]).await;
        propose(client, &repo.id, &child.commit_id, "").await;
        let unproposed = client
            .land_change(land(&repo.id, &child.commit_id))
            .await
            .unwrap_err();
        assert_eq!(
            reason(&unproposed),
            (Code::FailedPrecondition, "NOT_PROPOSED".to_owned())
        );
        let ClientError::Rpc { metadata, .. } = &unproposed else {
            panic!("{unproposed:?}");
        };
        assert_eq!(
            metadata.get("change_id").map(String::as_str),
            Some(change.change_id.as_str())
        );

        // A proposal for a bookmark that is gone.
        bookmark(&repo, "feature", Some(&main.commit_id)).await;
        let other = commit_on(client, &repo.id, &main.commit_id, &[("e.txt", "e\n")]).await;
        propose(client, &repo.id, &other.commit_id, "feature").await;
        bookmark(&repo, "feature", None).await;
        let gone = client
            .land_change(land(&repo.id, &other.commit_id))
            .await
            .unwrap_err();
        assert_eq!(
            reason(&gone),
            (Code::FailedPrecondition, "DESTINATION_NOT_FOUND".to_owned())
        );

        // A change already on its (non-trunk) destination is refused, not
        // rebased onto itself.
        bookmark(&repo, "release", Some(&main.commit_id)).await;
        let released = commit_on(client, &repo.id, &main.commit_id, &[("r.txt", "r\n")]).await;
        propose(client, &repo.id, &released.commit_id, "release").await;
        bookmark(&repo, "release", Some(&released.commit_id)).await;
        let already = landed(client, land(&repo.id, &released.commit_id))
            .await
            .landing
            .unwrap();
        assert_eq!(already.outcome(), Outcome::Blocked, "{already:#?}");
        assert_eq!(already.reason(), Reason::Destination);
        assert_eq!(
            head_of(client, &repo.id, "release").await,
            released.commit_id
        );

        // A wait over ten minutes.
        let long = client
            .land_change(LandChangeRequest {
                wait_ms: 600_001,
                ..land(&repo.id, &change.commit_id)
            })
            .await
            .unwrap_err();
        assert_eq!(
            reason(&long),
            (Code::InvalidArgument, "INVALID_WAIT".to_owned())
        );
        daemon.stop().await;
    }
}

// 6, 9. A workspace that proposed `@`: amended at the gate, then landed,
// with a new working-copy commit on the landed one (S-121).
#[tokio::test(flavor = "multi_thread")]
async fn workspace_on_landed_commit() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let client = &daemon.client;
        let Setup { main, .. } = setup(&daemon, &repo, OPEN).await;
        let ws = client
            .create_workspace(CreateWorkspaceRequest {
                repo: repo.id.clone(),
                owner: OWNER.to_owned(),
                start: Some(v1::create_workspace_request::Start::NewOn(
                    main.commit_id.clone(),
                )),
                ..CreateWorkspaceRequest::default()
            })
            .await
            .unwrap()
            .workspace
            .unwrap();
        std::fs::write(Path::new(&ws.path).join("w.txt"), "w\n").unwrap();
        client
            .transition_change(TransitionChangeRequest {
                repo: repo.id.clone(),
                workspace: ws.id.clone(),
                revision: "@".to_owned(),
                to: State::Proposed.into(),
                ..TransitionChangeRequest::default()
            })
            .await
            .unwrap();
        // An edit after proposing: the proposal is amended.
        std::fs::write(Path::new(&ws.path).join("w.txt"), "w2\n").unwrap();
        let amended = client
            .land_change(LandChangeRequest {
                workspace: ws.id.clone(),
                ..land(&repo.id, "@")
            })
            .await
            .unwrap_err();
        assert_eq!(
            reason(&amended),
            (Code::FailedPrecondition, "PROPOSAL_AMENDED".to_owned())
        );
        client
            .transition_change(TransitionChangeRequest {
                repo: repo.id.clone(),
                workspace: ws.id.clone(),
                revision: "@".to_owned(),
                to: State::Proposed.into(),
                ..TransitionChangeRequest::default()
            })
            .await
            .unwrap();
        let response = landed(
            client,
            LandChangeRequest {
                workspace: ws.id.clone(),
                ..land(&repo.id, "@")
            },
        )
        .await;
        let landing = response.landing.unwrap();
        assert_eq!(landing.outcome(), Outcome::Landed, "{landing:#?}");
        let head = head_of(client, &repo.id, "main").await;
        assert_eq!(head, landing.changes[0].landed_commit_id);

        // The workspace is on a new empty change on top; an edit there does not
        // move main.
        let at = client
            .get_change(GetChangeRequest {
                repo: repo.id.clone(),
                workspace: ws.id.clone(),
                revision: "@".to_owned(),
                ..GetChangeRequest::default()
            })
            .await
            .unwrap()
            .change
            .unwrap();
        assert_eq!(at.parent_commit_ids, std::slice::from_ref(&head));
        assert!(at.empty);
        std::fs::write(Path::new(&ws.path).join("w.txt"), "w3\n").unwrap();
        client
            .snapshot_workspace(&repo.id, &ws.id, "")
            .await
            .unwrap();
        assert_eq!(head_of(client, &repo.id, "main").await, head);
        daemon.stop().await;
    }
}

const DAY: Duration = Duration::from_hours(24);

/// Unix milliseconds `ago` before now.
fn ms_ago(ago: Duration) -> i64 {
    let at = std::time::SystemTime::now() - ago;
    i64::try_from(at.duration_since(UNIX_EPOCH).unwrap().as_millis()).unwrap()
}

// 10. What a landing used outlives retention; its artifacts do not get a
// pin.
#[tokio::test(flavor = "multi_thread")]
async fn pins_survive_retention() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) =
            TestDaemon::with_synthetic_repo_and_on(backend, Preset::Small, |config| {
                no_automatic_snapshots(config);
                config.file.history.enabled = false;
                config.file.gc.undo_window = DAY;
                config.file.evidence.retention = DAY;
            })
            .await;
        daemon.handle.state().manager.scheduler().pause_watcher();
        let client = &daemon.client;
        let Setup { change, .. } = setup(&daemon, &repo, POLICY).await;
        propose(client, &repo.id, &change.commit_id, "").await;
        let key = trusted_key(client).await;
        let used = add(client, &repo.id, &change.tree_id, &key, backend).await;
        let landing = landed(client, land(&repo.id, &change.commit_id))
            .await
            .landing
            .unwrap();
        assert_eq!(landing.outcome(), Outcome::Landed, "{landing:#?}");
        // Evidence nobody landed with, on the same tree; then main moves on, so
        // the landed tree is no longer live.
        let bare = SigningKey::from_seed(&[7; 32]).unwrap();
        let unused = add(client, &repo.id, &change.tree_id, &bare, backend).await;
        let next = commit_on(client, &repo.id, &change.commit_id, &[("n.txt", "n\n")]).await;
        bookmark(&repo, "main", Some(&next.commit_id)).await;
        {
            let conn = rusqlite::Connection::open(daemon.state_dir().join("reef.sqlite3")).unwrap();
            for id in [&used.evidence_id, &unused.evidence_id] {
                conn.execute(
                    "UPDATE evidence SET added_at = ?1 WHERE id = ?2",
                    rusqlite::params![ms_ago(30 * DAY), id],
                )
                .unwrap();
            }
        }
        let reports = client
            .collect_garbage(&repo.id, false)
            .await
            .unwrap()
            .reports;
        assert_eq!(reports[0].evidence_error, "", "{reports:?}");
        let exists = async |id: &str| client.get_evidence(&repo.id, id).await.is_ok();
        assert!(
            exists(&used.evidence_id).await,
            "the landing's evidence stays"
        );
        assert!(!exists(&unused.evidence_id).await, "the rest expires");
        let after = client
            .get_landing(GetLandingRequest {
                repo: repo.id.clone(),
                id: landing.id.clone(),
                ..GetLandingRequest::default()
            })
            .await
            .unwrap()
            .landing
            .unwrap();
        assert_eq!(
            after.changes[0].pinned_evidence_ids,
            std::slice::from_ref(&used.evidence_id)
        );
        daemon.stop().await;
    }
}

// 15. `EvaluatePolicy` shows a policy the landing it would make.
#[tokio::test(flavor = "multi_thread")]
async fn evaluate_policy_previews_the_landing() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let client = &daemon.client;
        let Setup { main, change } = setup(&daemon, &repo, OPEN).await;
        propose(client, &repo.id, &change.commit_id, "").await;
        let moved = commit_on(client, &repo.id, &main.commit_id, &[("a.txt", "theirs\n")]).await;
        bookmark(&repo, "main", Some(&moved.commit_id)).await;
        let evaluation = client
            .evaluate_policy(v1::EvaluatePolicyRequest {
                repo: repo.id.clone(),
                revision: change.commit_id.clone(),
                include_input: true,
                ..v1::EvaluatePolicyRequest::default()
            })
            .await
            .unwrap()
            .evaluation
            .unwrap();
        let input: reef_policy::Input = serde_json::from_str(&evaluation.input_json).unwrap();
        assert_eq!(input.change.state, "proposed");
        assert_eq!(input.landing.destination, "trunk()");
        assert_eq!(input.landing.destination_commit, moved.commit_id);
        assert!(input.landing.rebased);
        assert_eq!(input.landing.overlap, ["a.txt"]);
        assert_eq!(evaluation.decision(), PolicyDecision::Block);
        daemon.stop().await;
    }
}

/// The change's latest landing, once it is no longer queued.
async fn finished(client: &Client, repo: &str, change: &str) -> v1::Landing {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Ok(response) = client
            .get_landing(GetLandingRequest {
                repo: repo.to_owned(),
                change: change.to_owned(),
                ..GetLandingRequest::default()
            })
            .await
        {
            let landing = response.landing.unwrap();
            if landing.outcome() != Outcome::Queued {
                return landing;
            }
        }
        assert!(Instant::now() < deadline, "the landing never finished");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// 8. The queue lands in order, and resumes at start.
#[tokio::test(flavor = "multi_thread")]
async fn queue_order_and_restart() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let client = &daemon.client;
        let Setup { main, change } = setup(&daemon, &repo, OPEN).await;
        let second = commit_on(client, &repo.id, &main.commit_id, &[("x.txt", "x\n")]).await;
        let third = commit_on(client, &repo.id, &main.commit_id, &[("y.txt", "y\n")]).await;
        for queued in [&change, &second, &third] {
            propose(client, &repo.id, &queued.commit_id, "").await;
            let response = landed(
                client,
                LandChangeRequest {
                    wait_ms: 0,
                    ..land(&repo.id, &queued.commit_id)
                },
            )
            .await;
            assert!(response.enqueue.is_some(), "{response:?}");
        }
        let mut ends = Vec::new();
        for queued in [&change, &second, &third] {
            let landing = finished(client, &repo.id, &queued.change_id).await;
            assert_eq!(landing.outcome(), Outcome::Landed, "{landing:#?}");
            ends.push(landing.finished_at.unwrap());
        }
        assert!(
            ends.windows(2)
                .all(|w| (w[0].seconds, w[0].nanos) <= (w[1].seconds, w[1].nanos)),
            "landed in queue order: {ends:?}"
        );

        // A queued change whose landing row a crash lost lands after a restart.
        let fourth = commit_on(
            client,
            &repo.id,
            &head_of(client, &repo.id, "main").await,
            &[("z.txt", "z\n")],
        )
        .await;
        propose(client, &repo.id, &fourth.commit_id, "").await;
        {
            let conn = rusqlite::Connection::open(daemon.state_dir().join("reef.sqlite3")).unwrap();
            conn.execute(
                "UPDATE lifecycle SET state = 'queued' WHERE change_id = ?1",
                [&fourth.change_id],
            )
            .unwrap();
        }
        let daemon = daemon.restart().await;
        let resumed = finished(&daemon.client, &repo.id, &fourth.change_id).await;
        assert_eq!(resumed.outcome(), Outcome::Landed, "{resumed:#?}");
        assert_eq!(
            head_of(&daemon.client, &repo.id, "main").await,
            resumed.changes[0].landed_commit_id
        );
        daemon.stop().await;
    }
}

// ---- R4.01 PR 1 test 4: landing request ids (ADR 0127 decision 14) ----

/// A request id of 16 to 64 characters of `[A-Za-z0-9_-]`.
const REQUEST_ID: &str = "request-0000000001";

/// A daemon with its remote listener on, a synthetic repository, and the
/// listener's address and certificate fingerprint.
async fn remote_fixture_on(
    backend: TestBackend,
) -> (TestDaemon, SyntheticRepo, SocketAddr, String) {
    let (daemon, repo) = TestDaemon::with_synthetic_repo_and_on(backend, Preset::Small, |config| {
        no_automatic_snapshots(config);
        config.file.history.enabled = false;
        config.file.remote.enabled = true;
        "127.0.0.1:0".clone_into(&mut config.file.remote.listen);
        config.file.remote.names = vec!["localhost".to_owned()];
    })
    .await;
    daemon.handle.state().manager.scheduler().pause_watcher();
    let deadline = Instant::now() + Duration::from_secs(10);
    let addr = loop {
        if let Some(addr) = daemon.handle.state().remote.bound_addr() {
            break addr;
        }
        assert!(Instant::now() < deadline, "the remote listener never bound");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let status = daemon.client.daemon_status(true).await.unwrap();
    let fingerprint = status.remote.unwrap().certificate.unwrap().fingerprint;
    (daemon, repo, addr, fingerprint)
}

/// A write token's remote client, and the token's id.
async fn remote_client(
    daemon: &TestDaemon,
    addr: SocketAddr,
    fingerprint: &str,
    name: &str,
) -> (Client, String) {
    let created = daemon
        .client
        .create_remote_token(name, v1::RemoteScope::Write, Some(Duration::from_hours(1)))
        .await
        .unwrap();
    let id = created.token.unwrap().id;
    let target = RemoteTarget {
        name: None,
        url: RemoteUrl {
            host: addr.ip().to_string(),
            port: addr.port(),
        },
        fingerprint: Some(fingerprint.to_owned()),
        token: Some(Token::new(&created.secret)),
    };
    let client = Client::connect_remote(&target).await.unwrap();
    (client, id)
}

/// A workspace on `base` with one file written, proposed for `trunk()`.
async fn proposed_workspace(
    client: &Client,
    repo: &SyntheticRepo,
    base: &str,
    owner: &str,
    file: &str,
) -> v1::Workspace {
    let ws = client
        .create_workspace(CreateWorkspaceRequest {
            repo: repo.id.clone(),
            owner: owner.to_owned(),
            start: Some(v1::create_workspace_request::Start::NewOn(base.to_owned())),
            ..CreateWorkspaceRequest::default()
        })
        .await
        .unwrap()
        .workspace
        .unwrap();
    std::fs::write(Path::new(&ws.path).join(file), "w\n").unwrap();
    client
        .transition_change(TransitionChangeRequest {
            repo: repo.id.clone(),
            workspace: ws.id.clone(),
            revision: "@".to_owned(),
            to: State::Proposed.into(),
            ..TransitionChangeRequest::default()
        })
        .await
        .unwrap();
    ws
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_request_id_returns_the_landed_landing() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let client = &daemon.client;
        let Setup { change, .. } = setup(&daemon, &repo, OPEN).await;
        propose(client, &repo.id, &change.commit_id, "").await;
        let request = LandChangeRequest {
            request_id: REQUEST_ID.to_owned(),
            ..land(&repo.id, &change.commit_id)
        };
        let first = client.land_change(request.clone()).await.unwrap();
        let landed_landing = first.landing.clone().unwrap();
        assert_eq!(
            landed_landing.outcome(),
            Outcome::Landed,
            "{landed_landing:#?}"
        );
        let head = head_of(client, &repo.id, "main").await;
        assert_eq!(head, landed_landing.changes[0].landed_commit_id);

        let again = client.land_change(request).await.unwrap();
        let repeat = again.landing.clone().unwrap();
        assert_eq!(repeat.id, landed_landing.id);
        assert_eq!(repeat.outcome(), Outcome::Landed, "{repeat:#?}");
        assert_eq!(
            repeat.changes[0].landed_commit_id,
            landed_landing.changes[0].landed_commit_id
        );
        assert!(again.operation.is_none(), "{again:?}");
        assert!(again.enqueue.is_none(), "{again:?}");
        assert!(again.snapshot.is_none(), "{again:?}");
        assert!(again.stack.is_empty(), "{again:?}");
        assert_eq!(head_of(client, &repo.id, "main").await, head);
        let listed = client
            .list_landings(
                ListLandingsRequest {
                    repo: repo.id.clone(),
                    ..ListLandingsRequest::default()
                },
                0,
            )
            .await
            .unwrap()
            .items;
        assert_eq!(listed.len(), 1, "one landing in all");
        daemon.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_request_id_is_not_judged_again() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let client = &daemon.client;
        let Setup { main, change } = setup(&daemon, &repo, POLICY).await;
        propose(client, &repo.id, &change.commit_id, "").await;
        let request = LandChangeRequest {
            request_id: REQUEST_ID.to_owned(),
            ..land(&repo.id, &change.commit_id)
        };
        let first = client.land_change(request.clone()).await.unwrap();
        let blocked = first.landing.clone().unwrap();
        assert_eq!(blocked.outcome(), Outcome::Blocked, "{blocked:#?}");
        assert_eq!(blocked.reason(), Reason::Policy);

        // Evidence that would land it now.
        let key = trusted_key(client).await;
        add(client, &repo.id, &change.tree_id, &key, backend).await;
        let again = client.land_change(request).await.unwrap();
        let repeat = again.landing.clone().unwrap();
        assert_eq!(repeat.id, blocked.id);
        assert_eq!(repeat.outcome(), Outcome::Blocked, "{repeat:#?}");
        assert_eq!(repeat.reason(), Reason::Policy);
        assert_eq!(repeat.attempts, blocked.attempts);
        assert_eq!(repeat.finished_at, blocked.finished_at);
        assert!(again.operation.is_none(), "{again:?}");
        assert!(again.enqueue.is_none(), "{again:?}");
        let still = change_at(client, &repo.id, &change.commit_id).await;
        assert_eq!(still.lifecycle.unwrap().state(), State::Proposed);
        assert_eq!(head_of(client, &repo.id, "main").await, main.commit_id);
        daemon.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_request_id_with_another_revision_is_refused() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let client = &daemon.client;
        let Setup { main, change } = setup(&daemon, &repo, OPEN).await;
        let other = commit_on(client, &repo.id, &main.commit_id, &[("y.txt", "y\n")]).await;
        propose(client, &repo.id, &change.commit_id, "").await;
        propose(client, &repo.id, &other.commit_id, "").await;
        let request = LandChangeRequest {
            request_id: REQUEST_ID.to_owned(),
            ..land(&repo.id, &change.commit_id)
        };
        let first = client.land_change(request.clone()).await.unwrap();
        let landing = first.landing.unwrap();
        assert_eq!(landing.outcome(), Outcome::Landed, "{landing:#?}");
        let head = head_of(client, &repo.id, "main").await;

        // Reused for another change.
        let another = client
            .land_change(LandChangeRequest {
                revision: other.commit_id.clone(),
                ..request.clone()
            })
            .await
            .unwrap_err();
        assert_eq!(
            reason(&another),
            (Code::InvalidArgument, "REQUEST_ID_REUSED".to_owned())
        );
        // Reused with an expected commit other than the stored one.
        let wrong = client
            .land_change(LandChangeRequest {
                expected_commit_id: main.commit_id.clone(),
                ..request.clone()
            })
            .await
            .unwrap_err();
        assert_eq!(
            reason(&wrong),
            (Code::InvalidArgument, "REQUEST_ID_REUSED".to_owned())
        );
        // With the stored commit it is the same request.
        let same = client
            .land_change(LandChangeRequest {
                expected_commit_id: change.commit_id.clone(),
                ..request
            })
            .await
            .unwrap();
        assert_eq!(same.landing.unwrap().id, landing.id);
        assert_eq!(head_of(client, &repo.id, "main").await, head);
        let still = change_at(client, &repo.id, &other.commit_id).await;
        assert_eq!(still.lifecycle.unwrap().state(), State::Proposed);
        daemon.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_request_id_from_another_workspace_is_refused() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let client = &daemon.client;
        let Setup { main, .. } = setup(&daemon, &repo, OPEN).await;
        let w1 = proposed_workspace(client, &repo, &main.commit_id, OWNER, "w1.txt").await;
        let w2 = proposed_workspace(client, &repo, &main.commit_id, OWNER, "w2.txt").await;
        let first = client
            .land_change(LandChangeRequest {
                workspace: w1.id.clone(),
                request_id: REQUEST_ID.to_owned(),
                ..land(&repo.id, "@")
            })
            .await
            .unwrap();
        let landing = first.landing.unwrap();
        assert_eq!(landing.outcome(), Outcome::Landed, "{landing:#?}");
        let reused = client
            .land_change(LandChangeRequest {
                workspace: w2.id.clone(),
                request_id: REQUEST_ID.to_owned(),
                ..land(&repo.id, "@")
            })
            .await
            .unwrap_err();
        assert_eq!(
            reason(&reused),
            (Code::InvalidArgument, "REQUEST_ID_REUSED".to_owned())
        );
        assert_eq!(
            head_of(client, &repo.id, "main").await,
            landing.changes[0].landed_commit_id
        );
        daemon.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_request_id_is_per_caller() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo, addr, fingerprint) = remote_fixture_on(backend).await;
        let client = &daemon.client;
        let Setup { change, .. } = setup(&daemon, &repo, POLICY).await;
        propose(client, &repo.id, &change.commit_id, "").await;
        let (token_a, _id_a) = remote_client(&daemon, addr, &fingerprint, "caller-a").await;
        let (token_b, id_b) = remote_client(&daemon, addr, &fingerprint, "caller-b").await;
        let request = LandChangeRequest {
            request_id: REQUEST_ID.to_owned(),
            ..land(&repo.id, &change.commit_id)
        };
        let blocked = token_a
            .land_change(request.clone())
            .await
            .unwrap()
            .landing
            .unwrap();
        assert_eq!(blocked.outcome(), Outcome::Blocked, "{blocked:#?}");

        // Evidence that would land it now; token B's call is judged anew.
        let key = trusted_key(client).await;
        add(client, &repo.id, &change.tree_id, &key, backend).await;
        let response = token_b.land_change(request).await.unwrap();
        let landing = response.landing.clone().unwrap();
        assert_eq!(landing.outcome(), Outcome::Landed, "{landing:#?}");
        assert_ne!(landing.id, blocked.id);
        let remote = landing.remote.clone().unwrap();
        assert_eq!(remote.token_id, id_b);
        assert_eq!(remote.token_name, "caller-b");
        assert!(response.enqueue.is_some());
        assert_eq!(
            head_of(client, &repo.id, "main").await,
            landing.changes[0].landed_commit_id
        );
        daemon.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_calls_with_one_request_id_record_one_landing() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let Setup { change, .. } = setup(&daemon, &repo, OPEN).await;
        propose(&daemon.client, &repo.id, &change.commit_id, "").await;
        let request = LandChangeRequest {
            request_id: REQUEST_ID.to_owned(),
            ..land(&repo.id, &change.commit_id)
        };
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let mut handles = Vec::new();
        for _ in 0..2 {
            let client = daemon.client.clone();
            let barrier = Arc::clone(&barrier);
            let request = request.clone();
            handles.push(tokio::spawn(async move {
                barrier.wait().await;
                client.land_change(request).await
            }));
        }
        let first = handles.remove(0).await.unwrap().unwrap();
        let second = handles.remove(0).await.unwrap().unwrap();
        let first = first.landing.unwrap();
        let second = second.landing.unwrap();
        assert_eq!(first.outcome(), Outcome::Landed, "{first:#?}");
        assert_eq!(first.id, second.id);

        let conn = rusqlite::Connection::open(daemon.state_dir().join("reef.sqlite3")).unwrap();
        let (rows, landing_id): (i64, String) = conn
            .query_row(
                "SELECT COUNT(*), MAX(landing_id) FROM landing_requests WHERE request_id = ?1",
                [REQUEST_ID],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(rows, 1, "one request id row");
        assert_eq!(landing_id, first.id);
        let landings: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM landings WHERE repo_id = ?1",
                [&repo.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(landings, 1, "one landing recorded");
        daemon.stop().await;
    }
}

// R4.01 PR 1 review B1: the request lock outlives the cancelled handler
// until the detached task writes its row, so a retry with the same id waits
// and returns the first call's landing instead of judging again.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_call_keeps_the_request_lock_until_its_row_is_written() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let client = &daemon.client;
        let Setup { change, .. } = setup(&daemon, &repo, OPEN).await;
        propose(client, &repo.id, &change.commit_id, "").await;
        let state = daemon.handle.state();
        let hold = hold_landing_enqueue().await;
        let request = LandChangeRequest {
            request_id: REQUEST_ID.to_owned(),
            ..land(&repo.id, &change.commit_id)
        };
        let first_handler = LandingHandler::new(Arc::clone(state));
        let first_request = request.clone();
        let first = tokio::spawn(async move {
            first_handler
                .land_change(tonic::Request::new(first_request))
                .await
        });
        landing_enqueue_reached().await;
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());

        // The first call's judged task is still inside `enqueue`; a retry with
        // the same id must wait for its row. With the lock held by the dropped
        // handler it would run the gate again and reach `enqueue` too.
        let retry_handler = LandingHandler::new(Arc::clone(state));
        let final_request = request;
        let retry_request = final_request.clone();
        let mut retry = Box::pin(async move {
            retry_handler
                .land_change(tonic::Request::new(retry_request))
                .await
        });
        tokio::select! {
            biased;
            result = &mut retry => {
                panic!("retry completed while the first call's row was not yet written: {result:?}")
            }
            () = tokio::task::yield_now() => {}
        }
        drop(hold);
        let response = retry.await.unwrap().into_inner();
        let landing = response.landing.unwrap();
        assert!(
            matches!(landing.outcome(), Outcome::Queued | Outcome::Landed),
            "{landing:#?}"
        );
        let rows = reef_daemon::testing::landing_requests(state, &repo.id);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].request_id, REQUEST_ID);
        assert_eq!(rows[0].landing_id, landing.id);
        let finished_landing = finished(client, &repo.id, &change.change_id).await;
        assert_eq!(finished_landing.id, landing.id);
        assert_eq!(
            finished_landing.outcome(),
            Outcome::Landed,
            "{finished_landing:#?}"
        );
        let again = client.land_change(final_request).await.unwrap();
        assert_eq!(again.landing.unwrap().id, landing.id);
        let landings = client
            .list_landings(
                ListLandingsRequest {
                    repo: repo.id.clone(),
                    ..ListLandingsRequest::default()
                },
                0,
            )
            .await
            .unwrap()
            .items;
        assert_eq!(landings.len(), 1, "one landing recorded");
        assert_eq!(
            head_of(client, &repo.id, "main").await,
            finished_landing.changes[0].landed_commit_id
        );
        daemon.stop().await;
    }
}

// R4.01 PR 1 brief's replacement rule: a row older than 24 hours does not
// dedupe a call with its key, and the call replaces it.
#[tokio::test(flavor = "multi_thread")]
async fn a_reused_request_id_older_than_a_day_is_judged_again() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let client = &daemon.client;
        let Setup { main, change } = setup(&daemon, &repo, OPEN).await;
        let other = commit_on(client, &repo.id, &main.commit_id, &[("y.txt", "y\n")]).await;
        propose(client, &repo.id, &change.commit_id, "").await;
        propose(client, &repo.id, &other.commit_id, "").await;
        let request = LandChangeRequest {
            request_id: REQUEST_ID.to_owned(),
            ..land(&repo.id, &change.commit_id)
        };
        let first = client
            .land_change(request.clone())
            .await
            .unwrap()
            .landing
            .unwrap();
        assert_eq!(first.outcome(), Outcome::Landed, "{first:#?}");
        {
            let conn = rusqlite::Connection::open(daemon.state_dir().join("reef.sqlite3")).unwrap();
            conn.execute(
                "UPDATE landing_requests SET created_at = ?1 WHERE request_id = ?2",
                rusqlite::params![ms_ago(25 * Duration::from_hours(1)), REQUEST_ID],
            )
            .unwrap();
        }
        let reused = client
            .land_change(LandChangeRequest {
                revision: other.commit_id.clone(),
                ..request
            })
            .await
            .unwrap();
        let landing = reused.landing.unwrap();
        assert_eq!(landing.outcome(), Outcome::Landed, "{landing:#?}");
        assert_ne!(landing.id, first.id);
        assert_eq!(
            head_of(client, &repo.id, "main").await,
            landing.changes[0].landed_commit_id
        );
        let rows = reef_daemon::testing::landing_requests(daemon.handle.state(), &repo.id);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].request_id, REQUEST_ID);
        assert_eq!(rows[0].commit_id, other.commit_id);
        assert_eq!(rows[0].landing_id, landing.id);
        daemon.stop().await;
    }
}

// R4.01 PR 1 review N3: a request_id that is not empty or 16 to 64
// characters of [A-Za-z0-9_-] is INVALID_ARGUMENT naming the field.
#[tokio::test(flavor = "multi_thread")]
async fn a_malformed_request_id_is_refused() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let client = &daemon.client;
        let Setup { change, .. } = setup(&daemon, &repo, OPEN).await;
        propose(client, &repo.id, &change.commit_id, "").await;
        let cases = [
            "a".repeat(15),
            "a".repeat(65),
            format!("request-{}!", "0".repeat(8)),
            format!("request {}", "0".repeat(9)),
        ];
        for bad in cases {
            let error = client
                .land_change(LandChangeRequest {
                    request_id: bad.clone(),
                    wait_ms: 0,
                    ..land(&repo.id, &change.commit_id)
                })
                .await
                .unwrap_err();
            assert_eq!(
                reason(&error),
                (Code::InvalidArgument, String::new()),
                "{bad:?}"
            );
            let ClientError::Rpc {
                metadata, message, ..
            } = &error
            else {
                panic!("{error:?}");
            };
            assert_eq!(
                metadata.get("field").map(String::as_str),
                Some("request_id"),
                "{bad:?}"
            );
            assert!(message.contains("request_id"), "{bad:?}: {message}");
        }
        let still = change_at(client, &repo.id, &change.commit_id).await;
        assert_eq!(still.lifecycle.unwrap().state(), State::Proposed);
        assert_eq!(
            reef_daemon::testing::landing_requests(daemon.handle.state(), &repo.id).len(),
            0
        );
        daemon.stop().await;
    }
}
