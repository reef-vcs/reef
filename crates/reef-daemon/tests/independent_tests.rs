//! Independent test authorship (R3.24, the brief's tests 8 to 12): the
//! `stack` input at the gate, in `EvaluatePolicy` and in a batch, and a
//! person's sign-off on the head satisfying the rule for the whole stack.
//!
//! The workspaces are created through the daemon so the changes carry
//! provenance records; tests that need an author write through one.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reef_api::v1::{
    self, AddEvidenceRequest, CreateIdentityRequest, CreateWorkspaceRequest, EditFilesRequest,
    EvaluatePolicyRequest, FileEdit, GetChangeRequest, GetLandingRequest, IdentityKind as Kind,
    LandChangeRequest, LandingOutcome as Outcome, LandingReason as Reason, LifecycleState as State,
    PolicyRuleKind, PolicyRuleStatus, ProvenanceDeclaration, SignedEvidence,
    TransitionChangeRequest, Workspace, edit_files_request, file_edit,
};
use reef_daemon::client::Client;
use reef_daemon::testing::{SyntheticRepo, TestDaemon, no_automatic_snapshots};
use reef_evidence::session::Actor;
use reef_evidence::{Claim, Outcome as Verdict, SigningKey, TreeDigest};
use reef_testing::synth::Preset;
use serde_json::{Map, Value};

/// A policy that lands on submitted trees, with `extra` after it.
fn policy(extra: &str) -> String {
    format!(
        r#"
version = 1

[owners]
identities = ["alice"]

[landing]
checks = "proposal"
{extra}
"#
    )
}

/// Code and its tests must come from changes with no author in common.
const INDEPENDENT: &str = r#"
[[independent_tests]]
name = "core-tests"
code = ["src/**"]
tests = ["tests/**"]
"#;

const OWNER: &str = "tester@host";

async fn fixture() -> (TestDaemon, SyntheticRepo) {
    let (daemon, repo) = TestDaemon::with_synthetic_repo_and(Preset::Small, |config| {
        no_automatic_snapshots(config);
        config.file.history.enabled = false;
    })
    .await;
    daemon.handle.state().manager.scheduler().pause_watcher();
    (daemon, repo)
}

/// A new commit on each of `files`, outside any workspace: no provenance.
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

/// Sets a local bookmark from outside the daemon, as `jj bookmark set` would.
async fn bookmark(repo: &SyntheticRepo, name: &str, commit: Option<&str>) {
    let (root, name, commit) = (
        repo.root.clone(),
        name.to_owned(),
        commit.map(str::to_owned),
    );
    tokio::task::spawn_blocking(move || {
        use jj_lib::backend::CommitId;
        use jj_lib::default_backend_factories::{
            default_backend_factories, default_working_copy_factories,
        };
        use jj_lib::op_store::RefTarget;
        use jj_lib::ref_name::RefName;
        let settings = reef_daemon::testing::test_settings();
        let workspace = jj_lib::default_backend_factories::default_workspace_loader_factory()
            .create(&root)
            .unwrap()
            .load(
                &settings,
                &default_backend_factories(),
                &default_working_copy_factories(),
            )
            .unwrap();
        let repo = pollster::block_on(workspace.repo_loader().load_at_head(None)).unwrap();
        let mut tx = repo.start_transaction();
        let target = commit.map_or_else(RefTarget::absent, |commit| {
            RefTarget::normal(CommitId::try_from_hex(&commit).unwrap())
        });
        tx.repo_mut()
            .set_local_bookmark_target(RefName::new(&name), target);
        pollster::block_on(tx.commit("bookmark set")).unwrap();
    })
    .await
    .unwrap();
}

/// `main` with `policy` on a base commit; alice exists.
async fn setup(client: &Client, repo: &SyntheticRepo, policy: &str) -> v1::Change {
    client
        .create_identity(CreateIdentityRequest {
            name: "alice".to_owned(),
            kind: Kind::Person.into(),
            ..CreateIdentityRequest::default()
        })
        .await
        .unwrap();
    let main = commit_on(
        client,
        &repo.id,
        "root()",
        &[("README.md", "base\n"), ("reef-policy.toml", policy)],
    )
    .await;
    bookmark(repo, "main", Some(&main.commit_id)).await;
    main
}

/// A workspace on a new change on `start`, declaring `client_session`.
async fn workspace_on(client: &Client, repo: &str, start: &str, client_session: &str) -> Workspace {
    client
        .create_workspace(CreateWorkspaceRequest {
            repo: repo.to_owned(),
            owner: OWNER.to_owned(),
            start: Some(v1::create_workspace_request::Start::NewOn(start.to_owned())),
            provenance: Some(ProvenanceDeclaration {
                client_session: Some(client_session.to_owned()),
                ..ProvenanceDeclaration::default()
            }),
            ..CreateWorkspaceRequest::default()
        })
        .await
        .unwrap()
        .workspace
        .unwrap()
}

/// Writes `file` in `ws` through the daemon, so the change has provenance.
async fn write(client: &Client, repo: &str, ws: &Workspace, file: &str, text: &str) -> v1::Change {
    client
        .edit_files(EditFilesRequest {
            repo: repo.to_owned(),
            workspace: ws.id.clone(),
            target: Some(edit_files_request::Target::Revision("@".to_owned())),
            edits: vec![FileEdit {
                path: file.to_owned(),
                action: Some(file_edit::Action::Content(text.as_bytes().to_vec())),
                executable: None,
            }],
            ..EditFilesRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap()
}

fn transition(repo: &str, revision: &str, to: State, stack: bool) -> TransitionChangeRequest {
    TransitionChangeRequest {
        repo: repo.to_owned(),
        revision: revision.to_owned(),
        to: to.into(),
        stack,
        ..TransitionChangeRequest::default()
    }
}

async fn propose_stack(client: &Client, repo: &str, head: &str) -> v1::TransitionChangeResponse {
    client
        .transition_change(transition(repo, head, State::Proposed, true))
        .await
        .unwrap()
}

fn land(repo: &str, revision: &str, wait_ms: u32) -> LandChangeRequest {
    LandChangeRequest {
        repo: repo.to_owned(),
        revision: revision.to_owned(),
        wait_ms,
        ..LandChangeRequest::default()
    }
}

/// The outcomes of a stack's landings, bottom first, the head last.
fn outcomes(response: &v1::LandChangeResponse) -> Vec<(Outcome, Reason)> {
    response
        .stack
        .iter()
        .chain(response.landing.iter())
        .map(|landing| (landing.outcome(), landing.reason()))
        .collect()
}

fn signed(
    kind: &str,
    verdict: Verdict,
    target: Option<&str>,
    tree: &str,
    key: &SigningKey,
) -> SignedEvidence {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let started = UNIX_EPOCH + Duration::from_secs(secs);
    let claim = Claim {
        kind: kind.to_owned(),
        result: verdict,
        target: target.map(str::to_owned),
        started_on: started,
        finished_on: started + Duration::from_secs(1),
        artifacts: Vec::new(),
        annotations: Map::new(),
    };
    SignedEvidence {
        envelope: claim
            .sign(&TreeDigest::git(tree).unwrap(), key)
            .unwrap()
            .to_bytes(),
        public_key: key.public_key().spki().to_vec(),
    }
}

async fn add(client: &Client, repo: &str, evidence: SignedEvidence) {
    client
        .add_evidence(AddEvidenceRequest {
            repo: repo.to_owned(),
            workspace: String::new(),
            envelope: evidence.envelope,
            public_key: evidence.public_key,
            revision: String::new(),
        })
        .await
        .unwrap();
}

/// Alice's sign-off on `tree`, as a person.
async fn sign_off(client: &Client, repo: &str, tree: &str) {
    let key = client
        .issue_session_key("alice", Actor::Human, None, "")
        .await
        .unwrap()
        .signing_key;
    add(
        client,
        repo,
        signed("signoff", Verdict::Pass, None, tree, &key),
    )
    .await;
}

/// The change's latest landing, once it is no longer queued.
async fn finished(client: &Client, repo: &str, change: &str) -> v1::Landing {
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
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
        assert!(
            std::time::Instant::now() < deadline,
            "the landing never finished"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Sets `revision`'s description; the change afterwards.
async fn describe(client: &Client, repo: &str, revision: &str, text: &str) -> v1::Change {
    client
        .describe_change(v1::DescribeChangeRequest {
            repo: repo.to_owned(),
            revision: revision.to_owned(),
            description: text.to_owned(),
            ..v1::DescribeChangeRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap()
}

async fn description(client: &Client, repo: &str, commit: &str) -> String {
    client
        .get_change(GetChangeRequest {
            repo: repo.to_owned(),
            revision: commit.to_owned(),
            skip_snapshot: true,
            ..GetChangeRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap()
        .description
}

/// Alice's code change, then her tests on it, with the client session each
/// workspace declares.
async fn code_then_tests(
    client: &Client,
    repo: &SyntheticRepo,
    main: &v1::Change,
    code_session: &str,
    tests_session: &str,
) -> (v1::Change, v1::Change) {
    let a_ws = workspace_on(client, &repo.id, &main.commit_id, code_session).await;
    let code = write(client, &repo.id, &a_ws, "src/a.rs", "fn a() {}\n").await;
    let code = describe(client, &repo.id, &code.change_id, "code\n").await;
    let b_ws = workspace_on(client, &repo.id, &code.commit_id, tests_session).await;
    let tests = write(client, &repo.id, &b_ws, "tests/a.rs", "#[test]\n").await;
    let tests = describe(client, &repo.id, &tests.change_id, "tests\n").await;
    (code, tests)
}

fn rule<'a>(evaluation: &'a v1::PolicyEvaluation, name: &str) -> &'a v1::PolicyRuleResult {
    evaluation
        .rules
        .iter()
        .find(|rule| rule.name == name)
        .unwrap_or_else(|| panic!("no rule {name} in {evaluation:#?}"))
}

// 8. Code and its tests by one client session block the stack.
#[tokio::test(flavor = "multi_thread")]
async fn code_and_tests_by_one_session_block_the_stack() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(client, &repo, &policy(INDEPENDENT)).await;
    let (_, tests) = code_then_tests(client, &repo, &main, "s1", "s1").await;
    propose_stack(client, &repo.id, &tests.commit_id).await;
    let response = client
        .land_change(land(&repo.id, &tests.commit_id, 60_000))
        .await
        .unwrap();
    assert_eq!(
        outcomes(&response),
        [
            (Outcome::Blocked, Reason::Policy),
            (Outcome::Blocked, Reason::UnlandedParents),
        ],
        "{response:#?}"
    );
    assert!(
        response.stack[0].message.contains("core-tests"),
        "{}",
        response.stack[0].message
    );
    daemon.stop().await;
}

// 9. Different authors land without a sign-off.
#[tokio::test(flavor = "multi_thread")]
async fn different_sessions_land() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(client, &repo, &policy(INDEPENDENT)).await;
    let (_, tests) = code_then_tests(client, &repo, &main, "s1", "s2").await;
    propose_stack(client, &repo.id, &tests.commit_id).await;
    let response = client
        .land_change(land(&repo.id, &tests.commit_id, 60_000))
        .await
        .unwrap();
    assert_eq!(
        outcomes(&response),
        [(Outcome::Landed, Reason::Unspecified); 2],
        "{response:#?}"
    );
    daemon.stop().await;
}

// 10. A sign-off on the head lands both, and both name the reviewer.
#[tokio::test(flavor = "multi_thread")]
async fn a_signoff_on_the_head_lands_both() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let text = format!(
        r#"
version = 1

[owners]
identities = ["alice"]

[landing]
checks = "proposal"

[history]
message = "summary"
trailers = ["change", "signoffs"]
{INDEPENDENT}
"#
    );
    let main = setup(client, &repo, &text).await;
    let (_, tests) = code_then_tests(client, &repo, &main, "s1", "s1").await;
    propose_stack(client, &repo.id, &tests.commit_id).await;
    sign_off(client, &repo.id, &tests.tree_id).await;
    let response = client
        .land_change(land(&repo.id, &tests.commit_id, 60_000))
        .await
        .unwrap();
    assert_eq!(
        outcomes(&response),
        [(Outcome::Landed, Reason::Unspecified); 2],
        "{response:#?}"
    );
    let below = response.stack[0].changes[0].landed_commit_id.clone();
    let head = response.landing.as_ref().unwrap().changes[0]
        .landed_commit_id
        .clone();
    for commit in [below, head] {
        let text = description(client, &repo.id, &commit).await;
        assert!(text.contains("Reviewed-by: alice"), "{commit}: {text:?}");
    }
    daemon.stop().await;
}

// 11. `EvaluatePolicy` sees the stack with `stack`, and one change without.
#[tokio::test(flavor = "multi_thread")]
async fn evaluate_policy_sees_the_stack() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(client, &repo, &policy(INDEPENDENT)).await;
    let (_, tests) = code_then_tests(client, &repo, &main, "s1", "s1").await;
    let response = client
        .evaluate_policy(EvaluatePolicyRequest {
            repo: repo.id.clone(),
            revision: tests.commit_id.clone(),
            stack: true,
            include_input: true,
            ..EvaluatePolicyRequest::default()
        })
        .await
        .unwrap();
    assert_eq!(response.members.len(), 2, "{response:#?}");
    let bottom = &response.members[0];
    assert!(!bottom.passes);
    assert_eq!(bottom.reason, "policy");
    let evaluation = bottom.evaluation.as_ref().unwrap();
    let result = rule(evaluation, "core-tests");
    assert_eq!(result.status(), PolicyRuleStatus::Unsatisfied);
    assert_eq!(result.kind(), PolicyRuleKind::IndependentTests);

    let alone = client
        .evaluate_policy(EvaluatePolicyRequest {
            repo: repo.id.clone(),
            revision: tests.commit_id.clone(),
            include_input: true,
            ..EvaluatePolicyRequest::default()
        })
        .await
        .unwrap()
        .evaluation
        .unwrap();
    assert_eq!(
        rule(&alone, "core-tests").status(),
        PolicyRuleStatus::Satisfied
    );
    let input: Value = serde_json::from_str(&alone.input_json).unwrap();
    assert_eq!(input["stack"]["size"], 1, "{input}");
    daemon.stop().await;
}

// 12. A batch's landing round judges its group.
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_judges_its_group() {
    let text = |when: &str| {
        format!(
            r#"
version = 1

[owners]
identities = ["alice"]

[landing]
checks = "proposal"
batch_wait = "0s"

[[independent_tests]]
name = "core-tests"
code = ["src/**"]
tests = ["tests/**"]
when = '{when}'
"#
        )
    };
    // One author: the bottom is returned at the landing round and the head
    // with it.
    {
        let (daemon, repo) = fixture().await;
        let client = &daemon.client;
        let main = setup(client, &repo, &text("batch.size > 0")).await;
        let (code, tests) = code_then_tests(client, &repo, &main, "s1", "s1").await;
        propose_stack(client, &repo.id, &tests.commit_id).await;
        client
            .land_change(land(&repo.id, &tests.commit_id, 0))
            .await
            .unwrap();
        let bottom = finished(client, &repo.id, &code.change_id).await;
        assert_eq!(
            (bottom.outcome(), bottom.reason()),
            (Outcome::Dequeued, Reason::Policy),
            "{bottom:#?}"
        );
        assert!(bottom.message.contains("core-tests"), "{}", bottom.message);
        let head = finished(client, &repo.id, &tests.change_id).await;
        assert_eq!(head.outcome(), Outcome::Dequeued, "{head:#?}");
        daemon.stop().await;
    }
    // Different authors: both land in one batch.
    {
        let (daemon, repo) = fixture().await;
        let client = &daemon.client;
        let main = setup(client, &repo, &text("batch.size > 0")).await;
        let (code, tests) = code_then_tests(client, &repo, &main, "s1", "s2").await;
        propose_stack(client, &repo.id, &tests.commit_id).await;
        client
            .land_change(land(&repo.id, &tests.commit_id, 0))
            .await
            .unwrap();
        for change in [&code, &tests] {
            let landing = finished(client, &repo.id, &change.change_id).await;
            assert_eq!(landing.outcome(), Outcome::Landed, "{landing:#?}");
        }
        daemon.stop().await;
    }
}
