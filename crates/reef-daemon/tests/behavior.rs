//! R3.22's tests 4 to 11: a `behavioral-diff` job names its base, accepts
//! only objects against it, evidence reads carry `behavior`, the gate and
//! a batch count a diff only against their base, and the landing service
//! asks with the right one.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reef_api::v1::{
    self, AddEvidenceRequest, ClaimJobRequest, CompleteJobRequest, CreateIdentityRequest,
    EditFilesRequest, ExecutorInfo, FileEdit, GetJobRequest, JobOutcome, LandChangeRequest,
    LandingOutcome as Outcome, ListEvidenceRequest, ListJobsRequest, ListProposalsRequest,
    SubmitJobRequest, TransitionChangeRequest, edit_files_request, file_edit, submit_job_request,
};
use reef_daemon::client::{Client, ClientError};
use reef_daemon::testing::{SyntheticRepo, TestDaemon, no_automatic_snapshots, test_settings};
use reef_evidence::session::Actor;
use reef_evidence::{
    Behavior, Claim, Outcome as Verdict, SigningKey, TestChange, TestState, TreeDigest,
};
use reef_testing::synth::Preset;
use serde_json::Map;

const KIND: &str = reef_evidence::BEHAVIORAL_DIFF;

/// The policy: `behavioral-diff` from alice's executor keys.
const POLICY: &str = r#"
version = 1

[owners]
identities = ["alice"]

[groups]
maintainers = ["alice"]

[attestors.local]
identities = ["alice"]
actors = ["executor"]

[[require]]
name = "behavior"
kinds = ["behavioral-diff"]
attestors = ["local"]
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

/// A merge of `left` and `right` with both their files, written from
/// outside the daemon as `jj new left right` would, then given `m.txt`
/// through the daemon.
async fn merge_of(client: &Client, repo: &SyntheticRepo, left: &str, right: &str) -> v1::Change {
    let (root, left, right) = (repo.root.clone(), left.to_owned(), right.to_owned());
    let commit = tokio::task::spawn_blocking(move || {
        use jj_lib::backend::CommitId;
        use jj_lib::default_backend_factories::{
            default_backend_factories, default_working_copy_factories,
        };
        use jj_lib::object_id::ObjectId as _;
        use jj_lib::repo::Repo as _;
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
        let parents: Vec<_> = [left, right]
            .iter()
            .map(|hex| {
                pollster::block_on(
                    tx.repo()
                        .store()
                        .get_commit_async(&CommitId::try_from_hex(hex).unwrap()),
                )
                .unwrap()
            })
            .collect();
        let tree =
            pollster::block_on(jj_lib::rewrite::merge_commit_trees(tx.repo(), &parents)).unwrap();
        let commit = pollster::block_on(
            tx.repo_mut()
                .new_commit(parents.iter().map(|p| p.id().clone()).collect(), tree)
                .set_description("merge")
                .write(),
        )
        .unwrap();
        pollster::block_on(tx.commit("merge")).unwrap();
        commit.id().hex()
    })
    .await
    .unwrap();
    // Its own edit, so it is not empty.
    client
        .edit_files(EditFilesRequest {
            repo: repo.id.clone(),
            target: Some(edit_files_request::Target::Revision(commit)),
            edits: vec![FileEdit {
                path: "m.txt".to_owned(),
                action: Some(file_edit::Action::Content(b"m\n".to_vec())),
                executable: None,
            }],
            ..EditFilesRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap()
}

/// Sets a local bookmark from outside the daemon, as `jj bookmark set`
/// would.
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

fn now() -> SystemTime {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    UNIX_EPOCH + Duration::from_secs(secs)
}

/// The counts of a [`Behavior`]: removed, newly skipped, the rest pass.
#[derive(Clone, Copy, Default)]
struct Counts {
    removed: u32,
    newly_skipped: u32,
}

/// A behavior against `base`: one newly failing test, `counts.removed`
/// removed, `counts.newly_skipped` newly skipped, ten unchanged.
fn behavior(base: &str, counts: Counts) -> Behavior {
    let Counts {
        removed,
        newly_skipped,
    } = counts;
    let mut changes = vec![TestChange {
        test: "suite::fails_now".to_owned(),
        before: TestState::Pass,
        after: TestState::Fail,
    }];
    changes.extend((0..removed).map(|n| TestChange {
        test: format!("suite::gone_{n}"),
        before: TestState::Pass,
        after: TestState::Absent,
    }));
    changes.extend((0..newly_skipped).map(|n| TestChange {
        test: format!("suite::skipped_{n}"),
        before: TestState::Pass,
        after: TestState::Skip,
    }));
    Behavior {
        base_tree: base.to_owned(),
        tests: 11 + newly_skipped,
        base_tests: 11 + removed + newly_skipped,
        newly_failing: 1,
        newly_passing: 0,
        newly_skipped,
        added: 0,
        removed,
        unchanged: 10,
        changes,
        changes_total: 1 + removed + newly_skipped,
        unknown: std::collections::BTreeMap::new(),
    }
}

/// A `kind` claim about `tree` with `verdict`, carrying `behavior`, signed
/// by `key`. The payload is written here, not by [`Claim::sign_with`], so
/// a behavior on another kind can be sent to be refused.
fn signed_behavior(
    kind: &str,
    verdict: Verdict,
    tree: &str,
    behavior: Option<&Behavior>,
    key: &SigningKey,
) -> v1::SignedEvidence {
    let started = now();
    let claim = Claim {
        kind: kind.to_owned(),
        result: verdict,
        target: None,
        started_on: started,
        finished_on: started + Duration::from_secs(1),
        artifacts: Vec::new(),
        annotations: Map::new(),
    };
    let mut statement =
        serde_json::to_value(claim.statement(&TreeDigest::git(tree).unwrap()).unwrap()).unwrap();
    if let Some(behavior) = behavior {
        statement["predicate"]["behavior"] = serde_json::to_value(behavior).unwrap();
    }
    let payload = serde_json::to_vec(&statement).unwrap();
    v1::SignedEvidence {
        envelope: key.sign(reef_evidence::PAYLOAD_TYPE, &payload).to_bytes(),
        public_key: key.public_key().spki().to_vec(),
    }
}

/// Alice's executor key: what the policy trusts.
async fn trusted_key(client: &Client) -> SigningKey {
    client
        .issue_session_key("alice", Actor::Executor, None, "")
        .await
        .unwrap()
        .signing_key
}

/// Adds `signed` and returns it as stored.
async fn add(client: &Client, repo: &str, signed: v1::SignedEvidence) -> v1::Evidence {
    client
        .add_evidence(AddEvidenceRequest {
            repo: repo.to_owned(),
            workspace: String::new(),
            envelope: signed.envelope,
            public_key: signed.public_key,
            revision: String::new(),
        })
        .await
        .unwrap()
        .evidence
        .unwrap()
}

/// A `behavioral-diff` pass on `tree` against `base`, added; its id.
async fn pass_against(
    client: &Client,
    repo: &str,
    tree: &str,
    base: &str,
    counts: Counts,
    key: &SigningKey,
) -> String {
    let behavior = behavior(base, counts);
    let signed = signed_behavior(KIND, Verdict::Pass, tree, Some(&behavior), key);
    add(client, repo, signed).await.evidence_id
}

/// `main` with the policy (`policy`) and `a.txt`; alice exists.
async fn setup(daemon: &TestDaemon, repo: &SyntheticRepo, policy: &str) -> v1::Change {
    let client = &daemon.client;
    client
        .create_identity(CreateIdentityRequest {
            name: "alice".to_owned(),
            kind: v1::IdentityKind::Person.into(),
            ..CreateIdentityRequest::default()
        })
        .await
        .unwrap();
    let main = commit_on(
        client,
        &repo.id,
        "root()",
        &[("a.txt", "a\n"), ("reef-policy.toml", policy)],
    )
    .await;
    bookmark(repo, "main", &main.commit_id).await;
    main
}

fn reason(error: &ClientError) -> (String, String) {
    (
        error.reason().to_owned(),
        error.metadata().get("field").cloned().unwrap_or_default(),
    )
}

/// A `behavioral-diff` job on `revision`, against `base` (its parent when
/// empty).
fn submit(repo: &str, source: submit_job_request::Source, base: &str) -> SubmitJobRequest {
    SubmitJobRequest {
        repo: repo.to_owned(),
        source: Some(source),
        kinds: vec![KIND.to_owned()],
        base_revision: base.to_owned(),
        ..SubmitJobRequest::default()
    }
}

fn revision(commit: &str) -> submit_job_request::Source {
    submit_job_request::Source::Revision(commit.to_owned())
}

// 4.
#[tokio::test(flavor = "multi_thread")]
async fn submit_names_the_base() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(&daemon, &repo, POLICY).await;
    let c = commit_on(client, &repo.id, &main.commit_id, &[("c.txt", "c\n")]).await;

    let first = client
        .submit_job(submit(&repo.id, revision(&c.commit_id), ""))
        .await
        .unwrap();
    assert!(first.created);
    let job = first.job.unwrap();
    let spec = job.spec.clone().unwrap();
    assert_eq!(spec.base_tree_id, main.tree_id);
    assert_eq!(spec.base_commit_id, main.commit_id);

    let named = client
        .submit_job(submit(&repo.id, revision(&c.commit_id), &main.commit_id))
        .await
        .unwrap();
    assert!(!named.created, "the same base is the same job");
    assert_eq!(named.job.unwrap().job_id, job.job_id);

    let sibling = commit_on(client, &repo.id, &main.commit_id, &[("s.txt", "s\n")]).await;
    let other = client
        .submit_job(submit(&repo.id, revision(&c.commit_id), &sibling.commit_id))
        .await
        .unwrap();
    assert!(other.created, "another base is another job");
    assert_eq!(
        other.job.unwrap().spec.unwrap().base_tree_id,
        sibling.tree_id
    );

    let base_field = ("INVALID_JOB_SPEC".to_owned(), "base".to_owned());
    let merge = merge_of(client, &repo, &c.commit_id, &sibling.commit_id).await;
    let refused = client
        .submit_job(submit(&repo.id, revision(&merge.commit_id), ""))
        .await
        .unwrap_err();
    assert_eq!(reason(&refused), base_field, "{refused:?}");

    let refused = client
        .submit_job(SubmitJobRequest {
            kinds: vec!["test".to_owned()],
            ..submit(&repo.id, revision(&c.commit_id), &main.commit_id)
        })
        .await
        .unwrap_err();
    assert_eq!(reason(&refused), base_field, "{refused:?}");

    let refused = client
        .submit_job(submit(
            &repo.id,
            submit_job_request::Source::TreeId(c.tree_id.clone()),
            "",
        ))
        .await
        .unwrap_err();
    assert_eq!(reason(&refused), base_field, "{refused:?}");
    let by_tree = client
        .submit_job(submit(
            &repo.id,
            submit_job_request::Source::TreeId(c.tree_id.clone()),
            &main.commit_id,
        ))
        .await
        .unwrap();
    assert_eq!(
        by_tree.job.unwrap().spec.unwrap().base_tree_id,
        main.tree_id
    );
}

/// Claims the next `behavioral-diff` job.
async fn claim(client: &Client) -> v1::ClaimJobResponse {
    client
        .claim_job(ClaimJobRequest {
            executor: Some(ExecutorInfo {
                name: "behavior-executor".to_owned(),
                version: "1".to_owned(),
                kinds: vec![KIND.to_owned()],
                labels: Vec::new(),
            }),
            protocol_version: 1,
            repos: Vec::new(),
            wait: Some(prost_types::Duration {
                seconds: 5,
                nanos: 0,
            }),
            lease: None,
        })
        .await
        .unwrap()
}

async fn complete(
    client: &Client,
    claimed: &v1::ClaimJobResponse,
    evidence: v1::SignedEvidence,
) -> Result<v1::CompleteJobResponse, ClientError> {
    client
        .complete_job(CompleteJobRequest {
            job_id: claimed.job.as_ref().unwrap().job_id.clone(),
            claim_token: claimed.claim_token.clone(),
            outcome: JobOutcome::Done.into(),
            evidence: vec![evidence],
            usage: None,
            message: String::new(),
        })
        .await
}

// 5.
#[tokio::test(flavor = "multi_thread")]
async fn a_job_takes_only_its_base() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(&daemon, &repo, POLICY).await;
    let key = trusted_key(client).await;
    let c = commit_on(client, &repo.id, &main.commit_id, &[("c.txt", "c\n")]).await;
    client
        .submit_job(submit(&repo.id, revision(&c.commit_id), ""))
        .await
        .unwrap();
    let claimed = claim(client).await;
    let job = claimed.job.clone().expect("a job");

    let mismatch = ("JOB_EVIDENCE_MISMATCH".to_owned(), "base".to_owned());
    let own = behavior(&c.tree_id, Counts::default());
    let refused = complete(
        client,
        &claimed,
        signed_behavior(KIND, Verdict::Pass, &c.tree_id, Some(&own), &key),
    )
    .await
    .unwrap_err();
    assert_eq!(reason(&refused), mismatch, "{refused:?}");
    let refused = complete(
        client,
        &claimed,
        signed_behavior(KIND, Verdict::Pass, &c.tree_id, None, &key),
    )
    .await
    .unwrap_err();
    assert_eq!(reason(&refused), mismatch, "{refused:?}");

    let right = behavior(&main.tree_id, Counts::default());
    complete(
        client,
        &claimed,
        signed_behavior(KIND, Verdict::Pass, &c.tree_id, Some(&right), &key),
    )
    .await
    .unwrap();
    let job = client
        .get_job(GetJobRequest {
            repo: repo.id.clone(),
            job_id: job.job_id,
        })
        .await
        .unwrap()
        .job
        .unwrap();
    assert_eq!(job.coverage.len(), 1, "{job:#?}");
    assert!(!job.coverage[0].evidence_id.is_empty(), "{job:#?}");
}

// 6.
#[tokio::test(flavor = "multi_thread")]
async fn evidence_reads_carry_the_behavior() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(&daemon, &repo, POLICY).await;
    let key = trusted_key(client).await;
    let c = commit_on(client, &repo.id, &main.commit_id, &[("c.txt", "c\n")]).await;
    let counts = Counts {
        removed: 1,
        newly_skipped: 1,
    };
    let stored = add(
        client,
        &repo.id,
        signed_behavior(
            KIND,
            Verdict::Fail,
            &c.tree_id,
            Some(&behavior(&main.tree_id, counts)),
            &key,
        ),
    )
    .await;
    let want = v1::EvidenceBehavior {
        base_tree_id: main.tree_id.clone(),
        tests: 12,
        base_tests: 13,
        newly_failing: 1,
        newly_passing: 0,
        newly_skipped: 1,
        added: 0,
        removed: 1,
        unchanged: 10,
        changes: [
            (
                "suite::fails_now",
                v1::TestOutcome::Pass,
                v1::TestOutcome::Fail,
            ),
            (
                "suite::gone_0",
                v1::TestOutcome::Pass,
                v1::TestOutcome::Absent,
            ),
            (
                "suite::skipped_0",
                v1::TestOutcome::Pass,
                v1::TestOutcome::Skip,
            ),
        ]
        .into_iter()
        .map(|(test, before, after)| v1::EvidenceTestChange {
            test: test.to_owned(),
            before: before.into(),
            after: after.into(),
        })
        .collect(),
        changes_total: 3,
    };
    assert_eq!(stored.behavior.as_ref(), Some(&want));
    let got = client
        .get_evidence(&repo.id, &stored.evidence_id)
        .await
        .unwrap()
        .evidence
        .unwrap();
    assert_eq!(got.behavior.as_ref(), Some(&want));
    let listed = client
        .list_evidence(
            ListEvidenceRequest {
                repo: repo.id.clone(),
                tree_id: c.tree_id.clone(),
                ..ListEvidenceRequest::default()
            },
            0,
        )
        .await
        .unwrap();
    assert_eq!(listed.items.len(), 1);
    assert_eq!(listed.items[0].behavior.as_ref(), Some(&want));

    let on_test = signed_behavior(
        "test",
        Verdict::Pass,
        &c.tree_id,
        Some(&behavior(&main.tree_id, Counts::default())),
        &key,
    );
    let refused = client
        .add_evidence(AddEvidenceRequest {
            repo: repo.id.clone(),
            workspace: String::new(),
            envelope: on_test.envelope,
            public_key: on_test.public_key,
            revision: String::new(),
        })
        .await
        .unwrap_err();
    assert_eq!(
        reason(&refused),
        ("INVALID_EVIDENCE".to_owned(), "behavior".to_owned()),
        "{refused:?}"
    );
}

/// Moves `main` forward to a child of `main` writing `ahead.txt`, so a
/// change on the old `main` has a parent other than the destination's head.
async fn advance(client: &Client, repo: &SyntheticRepo, main: &v1::Change) -> v1::Change {
    let head = commit_on(
        client,
        &repo.id,
        &main.commit_id,
        &[("ahead.txt", "ahead\n")],
    )
    .await;
    bookmark(repo, "main", &head.commit_id).await;
    assert_ne!(head.tree_id, main.tree_id);
    head
}

/// `revision` evaluated under the destination's policy, with its input.
async fn evaluated(client: &Client, repo: &str, revision: &str) -> v1::PolicyEvaluation {
    client
        .evaluate_policy(v1::EvaluatePolicyRequest {
            repo: repo.to_owned(),
            revision: revision.to_owned(),
            include_input: true,
            ..v1::EvaluatePolicyRequest::default()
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
        .unwrap_or_else(|| panic!("no rule {name}: {evaluation:#?}"))
}

// 7.
#[tokio::test(flavor = "multi_thread")]
async fn the_gate_counts_only_a_diff_against_the_parent() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(&daemon, &repo, POLICY).await;
    let key = trusted_key(client).await;
    let c = commit_on(client, &repo.id, &main.commit_id, &[("c.txt", "c\n")]).await;
    let head = advance(client, &repo, &main).await;

    let against = |base: String| {
        let (repo, tree, key) = (repo.id.clone(), c.tree_id.clone(), &key);
        async move { pass_against(client, &repo, &tree, &base, Counts::default(), key).await }
    };
    let own = against(c.tree_id.clone()).await;
    let ahead = against(head.tree_id.clone()).await;
    let block = evaluated(client, &repo.id, &c.commit_id).await;
    let seen: reef_policy::Input = serde_json::from_str(&block.input_json).unwrap();
    assert_eq!(seen.behavior_base, main.tree_id, "the parent, not the head");
    assert_eq!(block.decision(), v1::PolicyDecision::Block, "{block:#?}");
    let behavior = rule(&block, "behavior");
    assert_eq!(behavior.missing.len(), 1, "{behavior:#?}");
    assert_eq!(behavior.missing[0].kind, KIND);
    let mut rejected: Vec<(&str, &str)> = behavior.missing[0]
        .rejected
        .iter()
        .map(|r| (r.evidence_id.as_str(), r.why.as_str()))
        .collect();
    rejected.sort_unstable();
    let mut want = vec![(own.as_str(), "other_base"), (ahead.as_str(), "other_base")];
    want.sort_unstable();
    assert_eq!(rejected, want);

    let right = against(main.tree_id.clone()).await;
    let allow = evaluated(client, &repo.id, &c.commit_id).await;
    assert_eq!(allow.decision(), v1::PolicyDecision::Allow, "{allow:#?}");
    assert_eq!(rule(&allow, "behavior").evidence_ids, [right]);
}

// 8.
#[tokio::test(flavor = "multi_thread")]
async fn cel_reads_the_counts() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let policy = format!(
        "{POLICY}
[[signoff]]
name = \"tests-removed\"
paths = [\"**\"]
when = 'evidence.exists(e, e.kind == \"behavioral-diff\" && \"local\" in e.attestors && e.behavior.removed + e.behavior.newly_skipped > 0)'
groups = [\"maintainers\"]
"
    );
    let main = setup(&daemon, &repo, &policy).await;
    let key = trusted_key(client).await;

    let removing = commit_on(client, &repo.id, &main.commit_id, &[("r.txt", "r\n")]).await;
    let counts = Counts {
        removed: 1,
        newly_skipped: 0,
    };
    pass_against(
        client,
        &repo.id,
        &removing.tree_id,
        &main.tree_id,
        counts,
        &key,
    )
    .await;
    let evaluation = evaluated(client, &repo.id, &removing.commit_id).await;
    assert_eq!(
        rule(&evaluation, "tests-removed").status(),
        v1::PolicyRuleStatus::Unsatisfied,
        "{evaluation:#?}"
    );

    let keeping = commit_on(client, &repo.id, &main.commit_id, &[("k.txt", "k\n")]).await;
    pass_against(
        client,
        &repo.id,
        &keeping.tree_id,
        &main.tree_id,
        Counts::default(),
        &key,
    )
    .await;
    let evaluation = evaluated(client, &repo.id, &keeping.commit_id).await;
    assert_eq!(
        rule(&evaluation, "tests-removed").status(),
        v1::PolicyRuleStatus::NotApplicable,
        "{evaluation:#?}"
    );
    assert_eq!(
        evaluation.decision(),
        v1::PolicyDecision::Allow,
        "{evaluation:#?}"
    );
}

// 9, the evaluation: a merge has no base, so nothing counts.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_has_no_base() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(&daemon, &repo, POLICY).await;
    let key = trusted_key(client).await;
    let c = commit_on(client, &repo.id, &main.commit_id, &[("c.txt", "c\n")]).await;
    let sibling = commit_on(client, &repo.id, &main.commit_id, &[("s.txt", "s\n")]).await;
    let m = merge_of(client, &repo, &c.commit_id, &sibling.commit_id).await;
    pass_against(
        client,
        &repo.id,
        &m.tree_id,
        &main.tree_id,
        Counts::default(),
        &key,
    )
    .await;

    let evaluation = evaluated(client, &repo.id, &m.commit_id).await;
    assert_eq!(
        evaluation.decision(),
        v1::PolicyDecision::Block,
        "{evaluation:#?}"
    );
    assert!(
        evaluation
            .diagnostics
            .iter()
            .any(|d| d.rule == "behavior" && d.field == KIND),
        "{evaluation:#?}"
    );
    assert_eq!(rule(&evaluation, "behavior").missing[0].kind, KIND);
}

/// `POLICY` with a `[landing]` table.
fn landing(table: &str) -> String {
    format!("{POLICY}\n[landing]\n{table}\n")
}

/// Proposes `change`.
async fn propose(client: &Client, repo: &str, change: &v1::Change) {
    client
        .transition_change(TransitionChangeRequest {
            repo: repo.to_owned(),
            revision: change.commit_id.clone(),
            to: v1::LifecycleState::Proposed.into(),
            actor: v1::TransitionActor::Agent.into(),
            ..TransitionChangeRequest::default()
        })
        .await
        .unwrap();
}

/// The jobs of the repository, newest first.
async fn jobs(client: &Client, repo: &str) -> Vec<v1::Job> {
    client
        .list_jobs(
            ListJobsRequest {
                repo: repo.to_owned(),
                ..ListJobsRequest::default()
            },
            100,
        )
        .await
        .unwrap()
        .items
}

/// `change`'s automatic status, once it is `state`.
async fn status_until(
    client: &Client,
    repo: &str,
    change: &v1::Change,
    state: v1::AutomaticState,
) -> v1::AutomaticStatus {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        let found = client
            .list_proposals(
                ListProposalsRequest {
                    repo: repo.to_owned(),
                    changes: vec![change.change_id.clone()],
                    ..ListProposalsRequest::default()
                },
                10,
            )
            .await
            .unwrap()
            .items
            .into_iter()
            .find(|entry| entry.change_id == change.change_id)
            .and_then(|entry| entry.automatic);
        if let Some(found) = &found
            && found.state() == state
        {
            return found.clone();
        }
        assert!(
            std::time::Instant::now() < deadline,
            "{} never became {state:?}: {found:#?}",
            change.change_id
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// 9, the landing: the service does not ask for a merge's behavioral diff.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_is_not_asked_for() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let old = setup(
        &daemon,
        &repo,
        &landing("checks = \"batch\"\nautomatic = false"),
    )
    .await;
    // Both of the merge's parents are on main, so nothing below it stops it.
    let main = commit_on(client, &repo.id, &old.commit_id, &[("n.txt", "n\n")]).await;
    bookmark(&repo, "main", &main.commit_id).await;
    let m = merge_of(client, &repo, &main.commit_id, &old.commit_id).await;
    propose(client, &repo.id, &m).await;
    let needs = status_until(client, &repo.id, &m, v1::AutomaticState::Needs).await;
    assert!(
        needs.message.contains("size(change.parents) == 1"),
        "{needs:#?}"
    );
    assert_eq!(needs.missing[0].kind, KIND, "{needs:#?}");
    let found = jobs(client, &repo.id).await;
    assert!(found.is_empty(), "{found:#?}");
}

// 10.
#[tokio::test(flavor = "multi_thread")]
async fn a_proposal_asks_against_its_parent() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(
        &daemon,
        &repo,
        &landing("checks = \"batch\"\nautomatic = false"),
    )
    .await;
    let c = commit_on(client, &repo.id, &main.commit_id, &[("c.txt", "c\n")]).await;
    advance(client, &repo, &main).await;
    propose(client, &repo.id, &c).await;
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let found = loop {
        let found = jobs(client, &repo.id).await;
        if !found.is_empty() {
            break found;
        }
        assert!(std::time::Instant::now() < deadline, "no job was asked for");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(found.len(), 1, "{found:#?}");
    let spec = found[0].spec.clone().unwrap();
    assert_eq!(spec.kinds, [KIND]);
    assert_eq!(spec.tree_id, c.tree_id);
    assert_eq!(spec.base_tree_id, main.tree_id);
    assert_eq!(spec.base_commit_id, main.commit_id);
}

/// Each claimed job's tree and base tree.
type Recorded = Arc<Mutex<Vec<(String, String)>>>;

/// The in-test executor: claims `behavioral-diff` jobs and signs a `pass`
/// against each job's base.
struct Executor {
    stop: Arc<AtomicBool>,
    jobs: Recorded,
    task: tokio::task::JoinHandle<()>,
}

impl Executor {
    fn start(client: &Client, key: SigningKey) -> Executor {
        let stop = Arc::new(AtomicBool::new(false));
        let jobs = Arc::new(Mutex::new(Vec::new()));
        let client = client.clone();
        let (stopping, seen) = (Arc::clone(&stop), Arc::clone(&jobs));
        let task = tokio::spawn(async move {
            while !stopping.load(Ordering::SeqCst) {
                let Ok(response) = client
                    .claim_job(ClaimJobRequest {
                        executor: Some(ExecutorInfo {
                            name: "behavior-executor".to_owned(),
                            version: "1".to_owned(),
                            kinds: vec![KIND.to_owned()],
                            labels: Vec::new(),
                        }),
                        protocol_version: 1,
                        repos: Vec::new(),
                        wait: Some(prost_types::Duration {
                            seconds: 1,
                            nanos: 0,
                        }),
                        lease: None,
                    })
                    .await
                else {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                };
                let Some(job) = response.job else {
                    continue;
                };
                let spec = job.spec.clone().unwrap();
                seen.lock()
                    .unwrap()
                    .push((spec.tree_id.clone(), spec.base_tree_id.clone()));
                let behavior = behavior(&spec.base_tree_id, Counts::default());
                let _ = client
                    .complete_job(CompleteJobRequest {
                        job_id: job.job_id.clone(),
                        claim_token: response.claim_token.clone(),
                        outcome: JobOutcome::Done.into(),
                        evidence: vec![signed_behavior(
                            KIND,
                            Verdict::Pass,
                            &spec.tree_id,
                            Some(&behavior),
                            &key,
                        )],
                        usage: None,
                        message: String::new(),
                    })
                    .await;
            }
        });
        Executor { stop, jobs, task }
    }

    fn jobs(&self) -> Vec<(String, String)> {
        self.jobs.lock().unwrap().clone()
    }

    async fn stop(self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.task.await;
    }
}

/// The change's latest landing, once it is no longer queued.
async fn finished(client: &Client, repo: &str, change: &str) -> v1::Landing {
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    loop {
        if let Ok(response) = client
            .get_landing(v1::GetLandingRequest {
                repo: repo.to_owned(),
                change: change.to_owned(),
                ..v1::GetLandingRequest::default()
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

/// `change`, on `parent`, with a pass on its own tree against `parent`'s,
/// proposed and queued.
async fn queue(
    client: &Client,
    repo: &str,
    change: &v1::Change,
    parent: &v1::Change,
    key: &SigningKey,
) {
    pass_against(
        client,
        repo,
        &change.tree_id,
        &parent.tree_id,
        Counts::default(),
        key,
    )
    .await;
    propose(client, repo, change).await;
    let response = client
        .land_change(LandChangeRequest {
            repo: repo.to_owned(),
            revision: change.commit_id.clone(),
            wait_ms: 0,
            actor: v1::TransitionActor::Agent.into(),
            ..LandChangeRequest::default()
        })
        .await
        .unwrap();
    assert_eq!(
        response.landing.as_ref().unwrap().outcome(),
        Outcome::Queued,
        "{response:#?}"
    );
}

// 11.
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_asks_against_the_destination() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(
        &daemon,
        &repo,
        &landing("batch_max = 2\nbatch_wait = \"1m\""),
    )
    .await;
    let key = trusted_key(client).await;
    let executor = Executor::start(client, trusted_key(client).await);
    let a = commit_on(client, &repo.id, &main.commit_id, &[("x.txt", "x\n")]).await;
    let b = commit_on(client, &repo.id, &main.commit_id, &[("y.txt", "y\n")]).await;
    let head = advance(client, &repo, &main).await;
    for change in [&a, &b] {
        queue(client, &repo.id, change, &main, &key).await;
    }
    let first = finished(client, &repo.id, &a.change_id).await;
    let second = finished(client, &repo.id, &b.change_id).await;
    assert_eq!(first.outcome(), Outcome::Landed, "{first:#?}");
    assert_eq!(second.outcome(), Outcome::Landed, "{second:#?}");
    let seen = executor.jobs();
    assert!(!seen.is_empty(), "the batch asked for nothing");
    for (tree, base) in &seen {
        assert_ne!(tree, &a.tree_id, "{seen:#?}");
        assert_ne!(tree, &b.tree_id, "{seen:#?}");
        assert_eq!(base, &head.tree_id, "the destination's head: {seen:#?}");
    }
    executor.stop().await;
}
