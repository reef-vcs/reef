//! Evidence and sign-offs across an edit (R3.48), and a person's sign-off
//! bound to the diff it was given on (#477).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use std::future::Future;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reef_api::v1::{
    self, AddEvidenceRequest, CreateIdentityRequest, EditFilesRequest, EvaluatePolicyRequest,
    FileEdit, GetLandingRequest, IdentityKind as Kind, LandChangeRequest,
    LandingOutcome as Outcome, LandingReason as Reason, LifecycleState as State,
    RebaseChangeRequest, SignedEvidence, TransitionCause, TransitionChangeRequest,
    edit_files_request, file_edit,
};
use reef_daemon::client::Client;
use reef_daemon::testing::{SyntheticRepo, TestDaemon, no_automatic_snapshots, test_settings};
use reef_evidence::session::Actor;
use reef_evidence::{Claim, Outcome as Verdict, SigningKey, TreeDigest};
use reef_testing::synth::Preset;
use serde_json::Map;

fn policy(extra: &str) -> String {
    format!(
        r#"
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
{extra}
"#
    )
}

/// A policy whose `review` rule asks for a person's `review` pass.
fn human_required() -> String {
    r#"
version = 1

[owners]
identities = ["alice"]

[landing]
checks = "proposal"

[attestors.people]
identities = ["alice"]
actors = ["human"]

[[require]]
name = "review"
kinds = ["review"]
attestors = ["people"]
"#
    .to_owned()
}

const REVIEWED: &str = r#"
[[transfer]]
name = "reviewed"
from = "earlier"
kinds = ["signoff", "lint"]
"#;

async fn fixture() -> (TestDaemon, SyntheticRepo) {
    let (daemon, repo) = TestDaemon::with_synthetic_repo_and(Preset::Small, |config| {
        no_automatic_snapshots(config);
        config.file.history.enabled = false;
    })
    .await;
    daemon.handle.state().manager.scheduler().pause_watcher();
    (daemon, repo)
}

async fn eventually<F, Fut>(what: &str, mut ready: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ready().await {
        assert!(Instant::now() < deadline, "timed out waiting: {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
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

async fn amend(client: &Client, repo: &str, revision: &str, files: &[(&str, &str)]) -> v1::Change {
    client
        .edit_files(EditFilesRequest {
            repo: repo.to_owned(),
            target: Some(edit_files_request::Target::Revision(revision.to_owned())),
            edits: edits(files),
            ..EditFilesRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap()
}

async fn bookmark(repo: &SyntheticRepo, name: &str, commit: &str) {
    let (root, name, commit) = (repo.root.clone(), name.to_owned(), commit.to_owned());
    tokio::task::spawn_blocking(move || {
        use jj_lib::backend::CommitId;
        use jj_lib::default_backend_factories::{
            default_backend_factories, default_working_copy_factories,
        };
        use jj_lib::op_store::RefTarget;
        use jj_lib::ref_name::RefName;
        let settings = test_settings();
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
        tx.repo_mut().set_local_bookmark_target(
            RefName::new(&name),
            RefTarget::normal(CommitId::try_from_hex(&commit).unwrap()),
        );
        pollster::block_on(tx.commit("bookmark set")).unwrap();
    })
    .await
    .unwrap();
}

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
        &[
            ("a.txt", "a\n"),
            ("b.txt", "b\n"),
            ("reef-policy.toml", policy),
        ],
    )
    .await;
    bookmark(repo, "main", &main.commit_id).await;
    main
}

async fn move_main(client: &Client, repo: &SyntheticRepo, main: &v1::Change) -> v1::Change {
    let moved = commit_on(client, &repo.id, &main.commit_id, &[("b.txt", "b2\n")]).await;
    bookmark(repo, "main", &moved.commit_id).await;
    moved
}

async fn transition(client: &Client, repo: &str, revision: &str, to: State, stack: bool) {
    client
        .transition_change(TransitionChangeRequest {
            repo: repo.to_owned(),
            revision: revision.to_owned(),
            to: to.into(),
            destination: if to == State::Proposed {
                "main".to_owned()
            } else {
                String::new()
            },
            stack,
            actor: v1::TransitionActor::Agent.into(),
            ..TransitionChangeRequest::default()
        })
        .await
        .unwrap();
}

async fn propose(client: &Client, repo: &str, revision: &str) {
    transition(client, repo, revision, State::Proposed, false).await;
}

async fn rebase(client: &Client, repo: &str, revision: &str) -> v1::Change {
    client
        .rebase_change(RebaseChangeRequest {
            repo: repo.to_owned(),
            revision: revision.to_owned(),
            onto: "main".to_owned(),
            skip_fetch: true,
            ..RebaseChangeRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap()
}

async fn land(client: &Client, repo: &str, revision: &str) -> v1::LandChangeResponse {
    client
        .land_change(LandChangeRequest {
            repo: repo.to_owned(),
            revision: revision.to_owned(),
            wait_ms: 60_000,
            actor: v1::TransitionActor::Agent.into(),
            ..LandChangeRequest::default()
        })
        .await
        .unwrap()
}

fn signed(kind: &str, tree: &str, key: &SigningKey) -> SignedEvidence {
    signed_as(kind, tree, key, Verdict::Pass)
}

fn signed_as(kind: &str, tree: &str, key: &SigningKey, result: Verdict) -> SignedEvidence {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let started = UNIX_EPOCH + Duration::from_secs(secs);
    let claim = Claim {
        kind: kind.to_owned(),
        result,
        target: None,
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

/// Adds `evidence`, linked to the change at `revision` (a commit) as
/// `reef evidence add -r` does, or to no change when it is empty.
async fn add(client: &Client, repo: &str, evidence: SignedEvidence, revision: &str) {
    client
        .add_evidence(AddEvidenceRequest {
            repo: repo.to_owned(),
            workspace: String::new(),
            envelope: evidence.envelope,
            public_key: evidence.public_key,
            revision: revision.to_owned(),
        })
        .await
        .unwrap();
}

/// Alice's sign-off and a passing lint on `at`, each linked to `at`'s
/// commit as `reef evidence add -r` links them, or to no change when
/// `linked` is false.
async fn review_as(client: &Client, repo: &str, at: &v1::Change, linked: bool) {
    let revision = if linked { at.commit_id.as_str() } else { "" };
    let person = client
        .issue_session_key("alice", Actor::Human, None, "")
        .await
        .unwrap()
        .signing_key;
    add(
        client,
        repo,
        signed("signoff", &at.tree_id, &person),
        revision,
    )
    .await;
    let executor = client
        .issue_session_key("alice", Actor::Executor, None, "")
        .await
        .unwrap()
        .signing_key;
    add(
        client,
        repo,
        signed("lint", &at.tree_id, &executor),
        revision,
    )
    .await;
}

async fn review(client: &Client, repo: &str, at: &v1::Change) {
    review_as(client, repo, at, true).await;
}

async fn describe(client: &Client, repo: &str, revision: &str, description: &str) -> v1::Change {
    client
        .describe_change(v1::DescribeChangeRequest {
            repo: repo.to_owned(),
            revision: revision.to_owned(),
            description: description.to_owned(),
            ..v1::DescribeChangeRequest::default()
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

fn rule<'a>(evaluation: &'a v1::PolicyEvaluation, name: &str) -> &'a v1::PolicyRuleResult {
    evaluation
        .rules
        .iter()
        .find(|rule| rule.name == name)
        .unwrap_or_else(|| panic!("no rule {name} in {evaluation:#?}"))
}

/// What a rule carried: each object's kind, version commit, edit and rule.
type Carried<'a> = Vec<(&'a str, &'a str, &'a str, &'a str)>;

fn carried(result: &v1::PolicyRuleResult) -> Carried<'_> {
    result
        .transferred
        .iter()
        .map(|t| {
            (
                t.kind.as_str(),
                t.commit_id.as_str(),
                t.edit.as_str(),
                t.rule.as_str(),
            )
        })
        .collect()
}

async fn rebased_after_review(
    client: &Client,
    repo: &SyntheticRepo,
    main: &v1::Change,
) -> v1::Change {
    let x = commit_on(client, &repo.id, &main.commit_id, &[("a.txt", "x\n")]).await;
    propose(client, &repo.id, &x.change_id).await;
    review(client, &repo.id, &x).await;
    move_main(client, repo, main).await;
    let now = rebase(client, &repo.id, &x.change_id).await;
    assert_ne!(now.commit_id, x.commit_id);
    propose(client, &repo.id, &x.change_id).await;
    x
}

#[tokio::test(flavor = "multi_thread")]
async fn a_signoff_survives_a_rebase_and_lands() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(client, &repo, &policy(REVIEWED)).await;
    let x = rebased_after_review(client, &repo, &main).await;

    let response = land(client, &repo.id, &x.change_id).await;
    let landing = response.landing.unwrap();
    assert_eq!(landing.outcome(), Outcome::Landed, "{landing:#?}");

    let landed = client
        .get_landing(GetLandingRequest {
            repo: repo.id.clone(),
            change: x.change_id.clone(),
            ..GetLandingRequest::default()
        })
        .await
        .unwrap()
        .landing
        .unwrap();
    let evaluation = landed.changes[0].evaluation.as_ref().unwrap();
    assert_eq!(
        carried(rule(evaluation, "review")),
        [("signoff", x.commit_id.as_str(), "rebased", "reviewed")]
    );
    assert_eq!(
        carried(rule(evaluation, "checks")),
        [("lint", x.commit_id.as_str(), "rebased", "reviewed")]
    );
    assert_eq!(evaluation.earlier.len(), 1, "{evaluation:#?}");
    assert_eq!(evaluation.earlier[0].commit_id, x.commit_id);
    assert_eq!(evaluation.earlier[0].tree_id, x.tree_id);
    assert_eq!(evaluation.earlier[0].edit, "rebased");
    assert!(evaluation.earlier[0].rules[0].applies);
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_amend_needs_a_new_signoff() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(client, &repo, &policy(REVIEWED)).await;
    let x = commit_on(client, &repo.id, &main.commit_id, &[("a.txt", "x\n")]).await;
    propose(client, &repo.id, &x.change_id).await;
    review(client, &repo.id, &x).await;
    let amended = amend(client, &repo.id, &x.change_id, &[("a.txt", "x2\n")]).await;
    propose(client, &repo.id, &x.change_id).await;

    let response = land(client, &repo.id, &x.change_id).await;
    let landing = response.landing.unwrap();
    assert_eq!(
        (landing.outcome(), landing.reason()),
        (Outcome::Blocked, Reason::Policy),
        "{landing:#?}"
    );
    let evaluation = evaluate(client, &repo.id, &x.change_id).await;
    assert_eq!(
        rule(&evaluation, "review").status(),
        v1::PolicyRuleStatus::Unsatisfied
    );
    let earlier = &evaluation.earlier[0];
    assert_eq!(earlier.commit_id, x.commit_id);
    assert_eq!(earlier.edit, "amended");
    assert_eq!(earlier.edited_paths, ["a.txt"]);
    assert_eq!(earlier.edited_total, 1);
    assert_eq!(
        (
            earlier.rules[0].applies,
            earlier.rules[0].why.as_str(),
            earlier.rules[0].path.as_str()
        ),
        (false, "edited", "a.txt")
    );

    review(client, &repo.id, &amended).await;
    let response = land(client, &repo.id, &x.change_id).await;
    let landing = response.landing.unwrap();
    assert_eq!(landing.outcome(), Outcome::Landed, "{landing:#?}");
    let evaluation = landing.changes[0].evaluation.as_ref().unwrap();
    assert!(
        evaluation
            .rules
            .iter()
            .all(|rule| rule.transferred.is_empty()),
        "{evaluation:#?}"
    );
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_carried_dependent_keeps_its_signoff() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(client, &repo, &policy(REVIEWED)).await;
    let x = commit_on(client, &repo.id, &main.commit_id, &[("x.txt", "x\n")]).await;
    let y = commit_on(client, &repo.id, &x.commit_id, &[("y.txt", "y\n")]).await;
    transition(client, &repo.id, &y.change_id, State::Proposed, true).await;
    review(client, &repo.id, &y).await;
    amend(client, &repo.id, &x.change_id, &[("x.txt", "x2\n")]).await;
    eventually("Y is carried", || async {
        client
            .get_change(v1::GetChangeRequest {
                repo: repo.id.clone(),
                revision: y.change_id.clone(),
                skip_snapshot: true,
                ..v1::GetChangeRequest::default()
            })
            .await
            .unwrap()
            .change
            .unwrap()
            .lifecycle
            .and_then(|lifecycle| lifecycle.last)
            .is_some_and(|last| last.cause() == TransitionCause::Dependency)
    })
    .await;

    let evaluation = evaluate(client, &repo.id, &y.change_id).await;
    let review = rule(&evaluation, "review");
    assert_eq!(
        review.status(),
        v1::PolicyRuleStatus::Satisfied,
        "{evaluation:#?}"
    );
    assert_eq!(
        carried(review),
        [("signoff", y.commit_id.as_str(), "carried", "reviewed")]
    );
    assert_eq!(
        carried(rule(&evaluation, "checks")),
        [("lint", y.commit_id.as_str(), "carried", "reviewed")]
    );
    assert_eq!(evaluation.earlier[0].edit, "carried");
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_declined_round_carries_nothing() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(client, &repo, &policy(REVIEWED)).await;
    let x = commit_on(client, &repo.id, &main.commit_id, &[("a.txt", "x\n")]).await;
    propose(client, &repo.id, &x.change_id).await;
    review(client, &repo.id, &x).await;
    transition(client, &repo.id, &x.change_id, State::Declined, false).await;
    move_main(client, &repo, &main).await;
    rebase(client, &repo.id, &x.change_id).await;
    propose(client, &repo.id, &x.change_id).await;

    let evaluation = evaluate(client, &repo.id, &x.change_id).await;
    assert_eq!(
        rule(&evaluation, "review").status(),
        v1::PolicyRuleStatus::Unsatisfied
    );
    assert!(evaluation.earlier.is_empty(), "{evaluation:#?}");
    daemon.stop().await;
}

// Re-review of #471, round 2: commit binding alone let a sign-off given
// before a decline carry once the same commit was proposed again.
#[tokio::test(flavor = "multi_thread")]
async fn a_signoff_before_a_decline_does_not_carry_after_a_repropose() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(client, &repo, &policy(REVIEWED)).await;
    let x = commit_on(client, &repo.id, &main.commit_id, &[("a.txt", "x\n")]).await;
    propose(client, &repo.id, &x.change_id).await;
    review(client, &repo.id, &x).await;
    transition(client, &repo.id, &x.change_id, State::Declined, false).await;
    propose(client, &repo.id, &x.change_id).await;
    move_main(client, &repo, &main).await;
    rebase(client, &repo.id, &x.change_id).await;
    propose(client, &repo.id, &x.change_id).await;

    let evaluation = evaluate(client, &repo.id, &x.change_id).await;
    assert_eq!(versions(&evaluation), [(x.commit_id.as_str(), "rebased")]);
    let review = rule(&evaluation, "review");
    assert_eq!(
        (review.status(), carried(review)),
        (v1::PolicyRuleStatus::Unsatisfied, Vec::new()),
        "{evaluation:#?}"
    );
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_rule_nothing_carries() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(client, &repo, &policy("")).await;
    let x = rebased_after_review(client, &repo, &main).await;

    let response = land(client, &repo.id, &x.change_id).await;
    let landing = response.landing.unwrap();
    assert_eq!(
        (landing.outcome(), landing.reason()),
        (Outcome::Blocked, Reason::Policy),
        "{landing:#?}"
    );
    let evaluation = evaluate(client, &repo.id, &x.change_id).await;
    assert!(evaluation.earlier.is_empty(), "{evaluation:#?}");
    assert!(
        evaluation
            .rules
            .iter()
            .all(|rule| rule.transferred.is_empty())
    );
    daemon.stop().await;
}

async fn read_at(client: &Client, repo: &str, revision: &str, path: &str) -> String {
    let response = client
        .read_file(v1::ReadFileRequest {
            repo: repo.to_owned(),
            revision: revision.to_owned(),
            path: path.to_owned(),
            ..v1::ReadFileRequest::default()
        })
        .await
        .unwrap();
    String::from_utf8_lossy(&response.content).into_owned()
}

fn versions(evaluation: &v1::PolicyEvaluation) -> Vec<(&str, &str)> {
    evaluation
        .earlier
        .iter()
        .map(|version| (version.commit_id.as_str(), version.edit.as_str()))
        .collect()
}

/// The change at `x`'s tree again, on a newer `main`: a version whose own
/// diff sets b.txt back to b, reverting `main`'s fix (review of #471).
async fn reverted_on_main(
    client: &Client,
    repo: &SyntheticRepo,
    main: &v1::Change,
    x: &v1::Change,
) -> (v1::Change, v1::Change) {
    let fixed = move_main(client, repo, main).await;
    rebase(client, &repo.id, &x.change_id).await;
    let reverted = amend(client, &repo.id, &x.change_id, &[("b.txt", "b\n")]).await;
    assert_eq!(
        reverted.tree_id, x.tree_id,
        "the revert is at the reviewed tree"
    );
    propose(client, &repo.id, &x.change_id).await;
    (fixed, reverted)
}

/// The destination moves again, outside the change, and the change is
/// rebased and proposed.
async fn rebased_again(
    client: &Client,
    repo: &SyntheticRepo,
    fixed: &v1::Change,
    x: &v1::Change,
) -> v1::Change {
    let moved = commit_on(client, &repo.id, &fixed.commit_id, &[("c.txt", "c\n")]).await;
    bookmark(repo, "main", &moved.commit_id).await;
    let now = rebase(client, &repo.id, &x.change_id).await;
    propose(client, &repo.id, &x.change_id).await;
    now
}

// Review of #471: a later version at the reviewed tree, whose own diff
// reverts the destination's fix, does not carry the sign-off given while
// the first version was proposed.
#[tokio::test(flavor = "multi_thread")]
async fn a_version_at_the_reviewed_tree_does_not_launder_its_signoff() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(client, &repo, &policy(REVIEWED)).await;
    let x = commit_on(client, &repo.id, &main.commit_id, &[("a.txt", "x\n")]).await;
    propose(client, &repo.id, &x.change_id).await;
    review(client, &repo.id, &x).await;
    let (fixed, reverted) = reverted_on_main(client, &repo, &main, &x).await;
    rebased_again(client, &repo, &fixed, &x).await;

    let evaluation = evaluate(client, &repo.id, &x.change_id).await;
    for name in ["review", "checks"] {
        let result = rule(&evaluation, name);
        assert_eq!(
            (result.status(), carried(result)),
            (v1::PolicyRuleStatus::Unsatisfied, Vec::new()),
            "{evaluation:#?}"
        );
    }
    assert_eq!(
        versions(&evaluation),
        [
            (reverted.commit_id.as_str(), "rebased"),
            (x.commit_id.as_str(), "amended")
        ]
    );
    let response = land(client, &repo.id, &x.change_id).await;
    let landing = response.landing.unwrap();
    assert_eq!(
        (landing.outcome(), landing.reason()),
        (Outcome::Blocked, Reason::Policy),
        "{landing:#?}"
    );
    assert_eq!(read_at(client, &repo.id, "main", "b.txt").await, "b2\n");
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_signoff_on_the_version_it_was_given_on_carries() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(client, &repo, &policy(REVIEWED)).await;
    let x = commit_on(client, &repo.id, &main.commit_id, &[("a.txt", "x\n")]).await;
    propose(client, &repo.id, &x.change_id).await;
    let (fixed, reverted) = reverted_on_main(client, &repo, &main, &x).await;
    review(client, &repo.id, &reverted).await;
    rebased_again(client, &repo, &fixed, &x).await;

    let evaluation = evaluate(client, &repo.id, &x.change_id).await;
    let review = rule(&evaluation, "review");
    assert_eq!(
        review.status(),
        v1::PolicyRuleStatus::Satisfied,
        "{evaluation:#?}"
    );
    assert_eq!(
        carried(review),
        [(
            "signoff",
            reverted.commit_id.as_str(),
            "rebased",
            "reviewed"
        )]
    );
    assert_eq!(
        carried(rule(&evaluation, "checks")),
        [("lint", reverted.commit_id.as_str(), "rebased", "reviewed")]
    );
    assert_eq!(
        versions(&evaluation),
        [
            (reverted.commit_id.as_str(), "rebased"),
            (x.commit_id.as_str(), "amended")
        ]
    );
    let response = land(client, &repo.id, &x.change_id).await;
    let landing = response.landing.unwrap();
    assert_eq!(landing.outcome(), Outcome::Landed, "{landing:#?}");
    daemon.stop().await;
}

// Re-review of #471: a fail stored on an earlier version's tree after the
// change moved on still stops that version's older pass from carrying.
#[tokio::test(flavor = "multi_thread")]
async fn a_later_fail_on_an_earlier_tree_stops_its_carry() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(client, &repo, &policy(REVIEWED)).await;
    let x = rebased_after_review(client, &repo, &main).await;
    for (actor, kind) in [(Actor::Human, "signoff"), (Actor::Executor, "lint")] {
        let key = client
            .issue_session_key("alice", actor, None, "")
            .await
            .unwrap()
            .signing_key;
        add(
            client,
            &repo.id,
            signed_as(kind, &x.tree_id, &key, Verdict::Fail),
            "",
        )
        .await;
    }

    let evaluation = evaluate(client, &repo.id, &x.change_id).await;
    for name in ["review", "checks"] {
        let result = rule(&evaluation, name);
        assert_eq!(
            (result.status(), carried(result)),
            (v1::PolicyRuleStatus::Unsatisfied, Vec::new()),
            "{evaluation:#?}"
        );
    }
    daemon.stop().await;
}

/// The `review` and `checks` rules' carried objects, and whether `review`
/// is satisfied.
fn review_and_checks(
    evaluation: &v1::PolicyEvaluation,
) -> (v1::PolicyRuleStatus, Carried<'_>, Carried<'_>) {
    let review = rule(evaluation, "review");
    (
        review.status(),
        carried(review),
        carried(rule(evaluation, "checks")),
    )
}

// Re-review of #471 (fix round 2): a sign-off given while the change sat at
// a commit no transition recorded (`reef rebase` before `reef propose`)
// does not count through the recorded version at the same tree, whose own
// diff the person never saw. A check there still does: it describes the
// tree.
#[tokio::test(flavor = "multi_thread")]
async fn a_signoff_on_an_unrecorded_version_does_not_carry() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(client, &repo, &policy(REVIEWED)).await;
    let x = commit_on(
        client,
        &repo.id,
        &main.commit_id,
        &[("a.txt", "x\n"), ("b.txt", "b2\n")],
    )
    .await;
    propose(client, &repo.id, &x.change_id).await;
    let fixed = move_main(client, &repo, &main).await;
    let shown = rebase(client, &repo.id, &x.change_id).await;
    assert_eq!(shown.tree_id, x.tree_id, "its own diff is a.txt alone");
    review(client, &repo.id, &shown).await;
    let reverted = commit_on(
        client,
        &repo.id,
        &fixed.commit_id,
        &[("b.txt", "b\n"), ("c.txt", "c\n")],
    )
    .await;
    bookmark(&repo, "main", &reverted.commit_id).await;
    rebase(client, &repo.id, &x.change_id).await;
    let now = amend(client, &repo.id, &x.change_id, &[("b.txt", "b2\n")]).await;
    assert_ne!(now.tree_id, x.tree_id);
    propose(client, &repo.id, &x.change_id).await;

    let evaluation = evaluate(client, &repo.id, &x.change_id).await;
    assert_eq!(
        review_and_checks(&evaluation),
        (
            v1::PolicyRuleStatus::Unsatisfied,
            Vec::new(),
            vec![("lint", x.commit_id.as_str(), "rebased", "reviewed")]
        ),
        "{evaluation:#?}"
    );
    assert_eq!(versions(&evaluation), [(x.commit_id.as_str(), "rebased")]);
    let response = land(client, &repo.id, &x.change_id).await;
    let landing = response.landing.unwrap();
    assert_eq!(
        (landing.outcome(), landing.reason()),
        (Outcome::Blocked, Reason::Policy),
        "{landing:#?}"
    );
    assert_eq!(read_at(client, &repo.id, "main", "b.txt").await, "b\n");
    daemon.stop().await;
}

// Fix round 2: a sign-off added with no change (by tree alone) names no
// commit, so it carries from no version. A check still does.
#[tokio::test(flavor = "multi_thread")]
async fn a_signoff_by_tree_alone_does_not_carry() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(client, &repo, &policy(REVIEWED)).await;
    let x = commit_on(client, &repo.id, &main.commit_id, &[("a.txt", "x\n")]).await;
    propose(client, &repo.id, &x.change_id).await;
    review_as(client, &repo.id, &x, false).await;
    move_main(client, &repo, &main).await;
    rebase(client, &repo.id, &x.change_id).await;
    propose(client, &repo.id, &x.change_id).await;

    let evaluation = evaluate(client, &repo.id, &x.change_id).await;
    assert_eq!(
        review_and_checks(&evaluation),
        (
            v1::PolicyRuleStatus::Unsatisfied,
            Vec::new(),
            vec![("lint", x.commit_id.as_str(), "rebased", "reviewed")]
        ),
        "{evaluation:#?}"
    );
    daemon.stop().await;
}

// Fix round 2: a sign-off counts through the commit its first add linked
// it to. Added again for another change at the same tree, its link to
// that change is the second adder's word, not the signer's, so nothing
// carries through it.
#[tokio::test(flavor = "multi_thread")]
async fn a_signoff_added_again_for_another_change_does_not_carry() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(client, &repo, &policy(REVIEWED)).await;
    let read = commit_on(client, &repo.id, &main.commit_id, &[("a.txt", "x\n")]).await;
    let x = commit_on(client, &repo.id, &main.commit_id, &[("a.txt", "x\n")]).await;
    assert_eq!(read.tree_id, x.tree_id);
    assert_ne!(read.change_id, x.change_id);
    propose(client, &repo.id, &x.change_id).await;
    let person = client
        .issue_session_key("alice", Actor::Human, None, "")
        .await
        .unwrap()
        .signing_key;
    let signoff = signed("signoff", &x.tree_id, &person);
    add(client, &repo.id, signoff.clone(), &read.commit_id).await;
    add(client, &repo.id, signoff, &x.commit_id).await;
    move_main(client, &repo, &main).await;
    rebase(client, &repo.id, &x.change_id).await;
    propose(client, &repo.id, &x.change_id).await;

    let evaluation = evaluate(client, &repo.id, &x.change_id).await;
    let review = rule(&evaluation, "review");
    assert_eq!(
        (review.status(), carried(review)),
        (v1::PolicyRuleStatus::Unsatisfied, Vec::new()),
        "{evaluation:#?}"
    );
    daemon.stop().await;
}

// #477, the issue's reproduction: the reverted commit has the tree alice
// signed off, but its own diff reverts main's fix, so her sign-off does not
// count for it. The check still does: it describes the tree.
#[tokio::test(flavor = "multi_thread")]
async fn a_signoff_on_the_reviewed_tree_does_not_approve_another_diff() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(client, &repo, &policy("")).await;
    let x = commit_on(client, &repo.id, &main.commit_id, &[("a.txt", "x\n")]).await;
    propose(client, &repo.id, &x.change_id).await;
    review(client, &repo.id, &x).await;
    let (_fixed, reverted) = reverted_on_main(client, &repo, &main, &x).await;
    assert_eq!(reverted.tree_id, x.tree_id);

    let evaluation = evaluate(client, &repo.id, &x.change_id).await;
    assert_eq!(
        rule(&evaluation, "review").status(),
        v1::PolicyRuleStatus::Unsatisfied,
        "{evaluation:#?}"
    );
    assert_eq!(
        rule(&evaluation, "checks").status(),
        v1::PolicyRuleStatus::Satisfied,
        "a check describes the tree: {evaluation:#?}"
    );
    assert_eq!(evaluation.unbound.len(), 1, "{evaluation:#?}");
    let unbound = &evaluation.unbound[0];
    assert_eq!(
        (
            unbound.kind.as_str(),
            unbound.identity.as_str(),
            unbound.commit_id.as_str(),
            unbound.why.as_str()
        ),
        ("signoff", "alice", x.commit_id.as_str(), "diff")
    );
    assert_eq!(evaluation.unbound_total, 1);
    assert!(
        rule(&evaluation, "review")
            .message
            .contains(&x.commit_id[..12]),
        "the rule's message names the commit the sign-off was given on: {evaluation:#?}"
    );

    let response = land(client, &repo.id, &x.change_id).await;
    let landing = response.landing.unwrap();
    assert_eq!(
        (landing.outcome(), landing.reason()),
        (Outcome::Blocked, Reason::Policy),
        "{landing:#?}"
    );
    assert!(
        landing.message.contains(&reverted.commit_id[..12]),
        "the landing names the commit to sign: {landing:#?}"
    );
    assert_eq!(read_at(client, &repo.id, "main", "b.txt").await, "b2\n");

    review(client, &repo.id, &reverted).await;
    let response = land(client, &repo.id, &x.change_id).await;
    let landing = response.landing.unwrap();
    assert_eq!(landing.outcome(), Outcome::Landed, "{landing:#?}");
    daemon.stop().await;
}

// #477: a describe rewrites the commit and keeps the tree and the parent,
// so the own diff is the one alice read and her sign-off still counts.
#[tokio::test(flavor = "multi_thread")]
async fn a_signoff_counts_on_a_rewrite_with_the_same_diff() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(client, &repo, &policy("")).await;
    let x = commit_on(client, &repo.id, &main.commit_id, &[("a.txt", "x\n")]).await;
    propose(client, &repo.id, &x.change_id).await;
    review(client, &repo.id, &x).await;
    let described = describe(client, &repo.id, &x.change_id, "x, described").await;
    assert_ne!(described.commit_id, x.commit_id);
    assert_eq!(described.tree_id, x.tree_id);
    propose(client, &repo.id, &x.change_id).await;

    let evaluation = evaluate(client, &repo.id, &x.change_id).await;
    assert_eq!(
        rule(&evaluation, "review").status(),
        v1::PolicyRuleStatus::Satisfied,
        "{evaluation:#?}"
    );
    assert!(evaluation.unbound.is_empty(), "{evaluation:#?}");
    let response = land(client, &repo.id, &x.change_id).await;
    assert_eq!(
        response.landing.as_ref().unwrap().outcome(),
        Outcome::Landed,
        "{response:#?}"
    );
    daemon.stop().await;
}

// #477 decision 5: a person's pass stored by tree alone names no diff, so
// it counts toward no rule; a check still counts.
#[tokio::test(flavor = "multi_thread")]
async fn a_signoff_by_tree_alone_counts_nowhere() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(client, &repo, &policy("")).await;
    let x = commit_on(client, &repo.id, &main.commit_id, &[("a.txt", "x\n")]).await;
    propose(client, &repo.id, &x.change_id).await;
    review_as(client, &repo.id, &x, false).await;

    let evaluation = evaluate(client, &repo.id, &x.change_id).await;
    assert_eq!(
        review_and_checks(&evaluation).0,
        v1::PolicyRuleStatus::Unsatisfied,
        "{evaluation:#?}"
    );
    assert_eq!(evaluation.unbound.len(), 1, "{evaluation:#?}");
    let unbound = &evaluation.unbound[0];
    assert_eq!(
        (
            unbound.kind.as_str(),
            unbound.commit_id.as_str(),
            unbound.why.as_str()
        ),
        ("signoff", "", "no_link")
    );
    assert_eq!(
        rule(&evaluation, "checks").status(),
        v1::PolicyRuleStatus::Satisfied,
        "the lint describes the tree: {evaluation:#?}"
    );
    daemon.stop().await;
}

// #477 decision 1: a pass first added for another change is that adder's
// word about this diff, not the signer's, so it counts nowhere here.
#[tokio::test(flavor = "multi_thread")]
async fn a_signoff_linked_to_another_change_counts_nowhere() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(client, &repo, &policy("")).await;
    let read = commit_on(client, &repo.id, &main.commit_id, &[("a.txt", "x\n")]).await;
    let x = commit_on(client, &repo.id, &main.commit_id, &[("a.txt", "x\n")]).await;
    assert_eq!(read.tree_id, x.tree_id);
    assert_ne!(read.change_id, x.change_id);
    propose(client, &repo.id, &x.change_id).await;
    let person = client
        .issue_session_key("alice", Actor::Human, None, "")
        .await
        .unwrap()
        .signing_key;
    let signoff = signed("signoff", &x.tree_id, &person);
    add(client, &repo.id, signoff.clone(), &read.commit_id).await;
    add(client, &repo.id, signoff, &x.commit_id).await;

    let evaluation = evaluate(client, &repo.id, &x.change_id).await;
    assert_eq!(
        review_and_checks(&evaluation).0,
        v1::PolicyRuleStatus::Unsatisfied,
        "{evaluation:#?}"
    );
    assert_eq!(evaluation.unbound.len(), 1, "{evaluation:#?}");
    assert_eq!(
        (
            evaluation.unbound[0].why.as_str(),
            evaluation.unbound[0].commit_id.as_str()
        ),
        ("no_link", "")
    );
    daemon.stop().await;
}

// #477 decision 4: a link written before Reef recorded the base counts only
// on its exact commit; a rewrite at the same tree needs a new sign-off.
#[tokio::test(flavor = "multi_thread")]
async fn an_old_link_binds_only_its_commit() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(client, &repo, &policy("")).await;
    let x = commit_on(client, &repo.id, &main.commit_id, &[("a.txt", "x\n")]).await;
    propose(client, &repo.id, &x.change_id).await;
    review(client, &repo.id, &x).await;
    let conn = rusqlite::Connection::open(daemon.state_dir().join("reef.sqlite3")).unwrap();
    conn.execute("UPDATE evidence_links SET base_tree_id = NULL", [])
        .unwrap();
    drop(conn);
    let described = describe(client, &repo.id, &x.change_id, "x, described").await;
    assert_eq!(described.tree_id, x.tree_id);
    assert_ne!(described.commit_id, x.commit_id);
    propose(client, &repo.id, &x.change_id).await;

    let evaluation = evaluate(client, &repo.id, &x.change_id).await;
    assert_eq!(
        review_and_checks(&evaluation).0,
        v1::PolicyRuleStatus::Unsatisfied,
        "{evaluation:#?}"
    );
    assert_eq!(evaluation.unbound.len(), 1, "{evaluation:#?}");
    assert_eq!(
        (
            evaluation.unbound[0].why.as_str(),
            evaluation.unbound[0].commit_id.as_str()
        ),
        ("base_unknown", x.commit_id.as_str())
    );

    daemon.stop().await;

    // The same steps without the describe: the link's own commit is the
    // judged one, so it counts. A fresh repository, since the same person
    // signing the same tree again is the same object, which one change's
    // first add already owns.
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(client, &repo, &policy("")).await;
    let x = commit_on(client, &repo.id, &main.commit_id, &[("a.txt", "x\n")]).await;
    propose(client, &repo.id, &x.change_id).await;
    review(client, &repo.id, &x).await;
    let conn = rusqlite::Connection::open(daemon.state_dir().join("reef.sqlite3")).unwrap();
    conn.execute("UPDATE evidence_links SET base_tree_id = NULL", [])
        .unwrap();
    drop(conn);
    let evaluation = evaluate(client, &repo.id, &x.change_id).await;
    assert_eq!(
        review_and_checks(&evaluation).0,
        v1::PolicyRuleStatus::Satisfied,
        "{evaluation:#?}"
    );
    assert!(evaluation.unbound.is_empty(), "{evaluation:#?}");
    daemon.stop().await;
}

// #477 decision 3: every pass by a person's key is bound, whatever its
// kind, so a `[[require]]` with human attestors cannot count one given on
// another diff either.
#[tokio::test(flavor = "multi_thread")]
async fn a_persons_require_pass_is_bound_too() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(client, &repo, &human_required()).await;
    let x = commit_on(client, &repo.id, &main.commit_id, &[("a.txt", "x\n")]).await;
    propose(client, &repo.id, &x.change_id).await;
    let person = client
        .issue_session_key("alice", Actor::Human, None, "")
        .await
        .unwrap()
        .signing_key;
    let pass = signed("review", &x.tree_id, &person);
    add(client, &repo.id, pass, &x.commit_id).await;
    let (_fixed, _reverted) = reverted_on_main(client, &repo, &main, &x).await;

    let evaluation = evaluate(client, &repo.id, &x.change_id).await;
    let requirement = rule(&evaluation, "review");
    assert_eq!(
        requirement.status(),
        v1::PolicyRuleStatus::Unsatisfied,
        "{evaluation:#?}"
    );
    let rejected: Vec<(&str, &str)> = requirement.missing[0]
        .rejected
        .iter()
        .map(|rejected| (rejected.evidence_id.as_str(), rejected.why.as_str()))
        .collect();
    assert_eq!(rejected.len(), 1, "{evaluation:#?}");
    assert_eq!(rejected[0].1, "unbound");
    assert_eq!(evaluation.unbound.len(), 1, "{evaluation:#?}");
    assert_eq!(evaluation.unbound[0].kind, "review");
    daemon.stop().await;
}

// #477: an unbound pass is not in the input at all, so neither a CEL
// expression nor R3.21's priority rule can see it.
#[tokio::test(flavor = "multi_thread")]
async fn an_unbound_pass_is_not_in_the_input() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(client, &repo, &policy("")).await;
    let x = commit_on(client, &repo.id, &main.commit_id, &[("a.txt", "x\n")]).await;
    propose(client, &repo.id, &x.change_id).await;
    review(client, &repo.id, &x).await;
    let (_fixed, _reverted) = reverted_on_main(client, &repo, &main, &x).await;

    let evaluation = client
        .evaluate_policy(EvaluatePolicyRequest {
            repo: repo.id.clone(),
            revision: x.change_id.clone(),
            include_input: true,
            skip_snapshot: true,
            ..EvaluatePolicyRequest::default()
        })
        .await
        .unwrap()
        .evaluation
        .unwrap();
    let input: reef_policy::Input = serde_json::from_str(&evaluation.input_json).unwrap();
    let kinds: Vec<&str> = input
        .evidence
        .iter()
        .map(|evidence| evidence.kind.as_str())
        .collect();
    assert_eq!(kinds, ["lint"], "{input:#?}");
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "a measurement, run by hand"]
async fn earlier_versions_cost() {
    let (daemon, repo) = TestDaemon::with_synthetic_repo_and(Preset::Medium, |config| {
        no_automatic_snapshots(config);
        config.file.history.enabled = false;
    })
    .await;
    daemon.handle.state().manager.scheduler().pause_watcher();
    let client = &daemon.client;
    let with = policy(REVIEWED);
    let without = policy("");
    client
        .create_identity(CreateIdentityRequest {
            name: "alice".to_owned(),
            kind: Kind::Person.into(),
            ..CreateIdentityRequest::default()
        })
        .await
        .unwrap();
    let base = commit_on(client, &repo.id, "root()+", &[("reef-policy.toml", &with)]).await;
    bookmark(&repo, "main", &base.commit_id).await;
    let own: Vec<(String, String)> = (0..50)
        .map(|n| (format!("change/f{n:02}.txt"), format!("{n}\n")))
        .collect();
    let own: Vec<(&str, &str)> = own.iter().map(|(p, t)| (p.as_str(), t.as_str())).collect();
    let x = commit_on(client, &repo.id, &base.commit_id, &own).await;
    propose(client, &repo.id, &x.change_id).await;
    review(client, &repo.id, &x).await;
    let mut main = base;
    let time = |policy: String| {
        let id = repo.id.clone();
        let change = x.change_id.clone();
        async move {
            let started = Instant::now();
            let evaluation = client
                .evaluate_policy(EvaluatePolicyRequest {
                    repo: id,
                    revision: change,
                    policy: policy.into_bytes(),
                    skip_snapshot: true,
                    ..EvaluatePolicyRequest::default()
                })
                .await
                .unwrap()
                .evaluation
                .unwrap();
            (started.elapsed(), evaluation.earlier.len())
        }
    };
    for versions in 1..=8 {
        let moved: Vec<(String, String)> = (0..500)
            .map(|n| (format!("trunk{versions}/t{n:03}.txt"), format!("{n}\n")))
            .collect();
        let moved: Vec<(&str, &str)> = moved
            .iter()
            .map(|(p, t)| (p.as_str(), t.as_str()))
            .collect();
        main = commit_on(client, &repo.id, &main.commit_id, &moved).await;
        bookmark(&repo, "main", &main.commit_id).await;
        rebase(client, &repo.id, &x.change_id).await;
        propose(client, &repo.id, &x.change_id).await;
        if versions != 1 && versions != 8 {
            continue;
        }
        let (mut on, mut off) = (Vec::new(), Vec::new());
        for _ in 0..9 {
            let (took, offered) = time(with.clone()).await;
            assert_eq!(offered, versions);
            on.push(took);
            let (took, offered) = time(without.clone()).await;
            assert_eq!(offered, 0);
            off.push(took);
        }
        on.sort();
        off.sort();
        println!(
            "{versions} version(s): with the rule median {:?} (range {:?} to {:?}), without {:?} (range {:?} to {:?})",
            on[4], on[0], on[8], off[4], off[0], off[8]
        );
    }
    daemon.stop().await;
}
