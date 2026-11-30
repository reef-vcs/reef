//! R3.19's tests 15 to 20: the daemon reads a policy's `[targets]` from the
//! judged tree, the evaluator requires each target, the gate and a batch ask
//! executors only for the missing ones, and simulation judges each policy's
//! targets.
//!
//! The helpers copy `tests/transfer.rs` so that file stays untouched.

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
    EditFilesRequest, EvaluatePolicyRequest, ExecutorInfo, FileDelete, FileEdit, GetJobRequest,
    IdentityKind as Kind, JobOutcome, LandChangeRequest, LandingOutcome as Outcome,
    ListJobsRequest, PolicyDecision, SimulatePolicyRequest, TransitionChangeRequest,
    edit_files_request, file_edit,
};
use reef_daemon::client::Client;
use reef_daemon::testing::{SyntheticRepo, TestDaemon, no_automatic_snapshots};
use reef_evidence::session::Actor;
use reef_evidence::{Claim, Outcome as Verdict, SigningKey, TreeDigest};
use reef_testing::synth::Preset;
use serde_json::Map;

/// The policy: `test` per crate, from alice's executor keys, batches of two.
fn policy(pattern: &str) -> String {
    format!(
        r#"
version = 1

[owners]
identities = ["alice"]

[attestors.local]
identities = ["alice"]
actors = ["executor"]

[targets]
test = ["{pattern}"]

[[require]]
name = "checks"
kinds = ["test"]
attestors = ["local"]

[landing]
batch_max = 2
batch_wait = "1m"
"#
    )
}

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

/// A new commit on `on` deleting `path`.
async fn delete_on(client: &Client, repo: &str, on: &str, path: &str) -> v1::Change {
    client
        .edit_files(EditFilesRequest {
            repo: repo.to_owned(),
            target: Some(edit_files_request::Target::NewOn(on.to_owned())),
            edits: vec![FileEdit {
                path: path.to_owned(),
                action: Some(file_edit::Action::Delete(FileDelete {})),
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

fn signed(
    kind: &str,
    verdict: Verdict,
    target: Option<&str>,
    tree: &str,
    key: &SigningKey,
) -> v1::SignedEvidence {
    let started = now();
    let claim = Claim {
        kind: kind.to_owned(),
        result: verdict,
        target: target.map(str::to_owned),
        started_on: started,
        finished_on: started + Duration::from_secs(1),
        artifacts: Vec::new(),
        annotations: Map::new(),
    };
    v1::SignedEvidence {
        envelope: claim
            .sign(&TreeDigest::git(tree).unwrap(), key)
            .unwrap()
            .to_bytes(),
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

/// Adds a `pass` of `kind` on `tree`, for `target` (the whole check when
/// `None`), and returns its id.
async fn pass(
    client: &Client,
    repo: &str,
    tree: &str,
    kind: &str,
    target: Option<&str>,
    key: &SigningKey,
) -> String {
    let signed = signed(kind, Verdict::Pass, target, tree, key);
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
        .evidence_id
}

/// Adds a `fail` of `kind` on `tree`, for `target`.
async fn fail(
    client: &Client,
    repo: &str,
    tree: &str,
    kind: &str,
    target: Option<&str>,
    key: &SigningKey,
) -> String {
    let signed = signed(kind, Verdict::Fail, target, tree, key);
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
        .evidence_id
}

const FILES: [(&str, &str); 4] = [
    ("crates/a/Cargo.toml", "[package]\nname = \"a\"\n"),
    ("crates/a/lib.rs", "pub fn a() {}\n"),
    ("crates/b/Cargo.toml", "[package]\nname = \"b\"\n"),
    ("crates/b/lib.rs", "pub fn b() {}\n"),
];

/// `main` with the policy and both crates; alice exists.
async fn setup(daemon: &TestDaemon, repo: &SyntheticRepo, pattern: &str) -> v1::Change {
    let client = &daemon.client;
    client
        .create_identity(CreateIdentityRequest {
            name: "alice".to_owned(),
            kind: Kind::Person.into(),
            ..CreateIdentityRequest::default()
        })
        .await
        .unwrap();
    let policy = policy(pattern);
    let mut files = FILES.to_vec();
    files.push(("README.md", "base\n"));
    files.push(("reef-policy.toml", policy.as_str()));
    let main = commit_on(client, &repo.id, "root()", &files).await;
    bookmark(repo, "main", &main.commit_id).await;
    main
}

/// `main`'s policy at `revision` evaluated with its input.
async fn evaluated(client: &Client, repo: &str, revision: &str) -> v1::PolicyEvaluation {
    client
        .evaluate_policy(EvaluatePolicyRequest {
            repo: repo.to_owned(),
            revision: revision.to_owned(),
            include_input: true,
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
        .unwrap_or_else(|| panic!("no rule {name}: {evaluation:#?}"))
}

fn pairs(needs: &[v1::PolicyEvidenceNeed]) -> Vec<(&str, &str)> {
    needs
        .iter()
        .map(|need| (need.kind.as_str(), need.target.as_str()))
        .collect()
}

// 15.
#[tokio::test(flavor = "multi_thread")]
async fn eval_requires_each_target_on_the_tree() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(&daemon, &repo, "crates/*/Cargo.toml").await;
    let key = trusted_key(client).await;
    let change = commit_on(
        client,
        &repo.id,
        &main.commit_id,
        &[("crates/a/lib.rs", "pub fn a() -> u8 { 1 }\n")],
    )
    .await;

    let before = daemon.handle.state().policy.target_walks();
    let none = evaluated(client, &repo.id, &change.commit_id).await;
    assert_eq!(none.decision(), PolicyDecision::Block, "{none:#?}");
    assert_eq!(
        pairs(&rule(&none, "checks").missing),
        [("test", "crates/a"), ("test", "crates/b")]
    );
    let seen: reef_policy::Input = serde_json::from_str(&none.input_json).unwrap();
    assert_eq!(seen.targets.len(), 1);
    assert_eq!(seen.targets[0].kind, "test");
    assert_eq!(seen.targets[0].patterns, ["crates/*/Cargo.toml"]);
    assert_eq!(seen.targets[0].targets, ["crates/a", "crates/b"]);
    assert!(!seen.targets[0].cut);

    let a = pass(
        client,
        &repo.id,
        &change.tree_id,
        "test",
        Some("crates/a"),
        &key,
    )
    .await;
    let partial = evaluated(client, &repo.id, &change.commit_id).await;
    assert_eq!(
        pairs(&rule(&partial, "checks").missing),
        [("test", "crates/b")]
    );

    let b = pass(
        client,
        &repo.id,
        &change.tree_id,
        "test",
        Some("crates/b"),
        &key,
    )
    .await;
    let allow = evaluated(client, &repo.id, &change.commit_id).await;
    assert_eq!(allow.decision(), PolicyDecision::Allow, "{allow:#?}");
    let checks = rule(&allow, "checks");
    assert_eq!(checks.evidence_ids, [a, b]);
    assert_eq!(
        daemon.handle.state().policy.target_walks(),
        before + 1,
        "one walk serves three evaluations of the same tree"
    );
}

// 16.
#[tokio::test(flavor = "multi_thread")]
async fn a_whole_pass_stands_and_a_newer_target_fail_blocks() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(&daemon, &repo, "crates/*/Cargo.toml").await;
    let key = trusted_key(client).await;
    let change = commit_on(
        client,
        &repo.id,
        &main.commit_id,
        &[("crates/a/lib.rs", "pub fn a() -> u8 { 2 }\n")],
    )
    .await;
    pass(client, &repo.id, &change.tree_id, "test", None, &key).await;
    let allow = evaluated(client, &repo.id, &change.commit_id).await;
    assert_eq!(allow.decision(), PolicyDecision::Allow, "{allow:#?}");

    let failed = fail(
        client,
        &repo.id,
        &change.tree_id,
        "test",
        Some("crates/b"),
        &key,
    )
    .await;
    let block = evaluated(client, &repo.id, &change.commit_id).await;
    assert_eq!(block.decision(), PolicyDecision::Block, "{block:#?}");
    let checks = rule(&block, "checks");
    assert_eq!(pairs(&checks.failed), [("test", "crates/b")]);
    assert_eq!(checks.failed[0].evidence_ids, [failed]);
}

// 17.
#[tokio::test(flavor = "multi_thread")]
async fn markers_on_the_change_decide_its_targets() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(&daemon, &repo, "crates/*/Cargo.toml").await;
    let added = commit_on(
        client,
        &repo.id,
        &main.commit_id,
        &[
            ("crates/c/Cargo.toml", "[package]\nname = \"c\"\n"),
            ("crates/c/lib.rs", "pub fn c() {}\n"),
        ],
    )
    .await;
    let evaluation = evaluated(client, &repo.id, &added.commit_id).await;
    let missing = pairs(&rule(&evaluation, "checks").missing);
    assert!(missing.contains(&("test", "crates/c")), "{missing:?}");
    assert!(missing.contains(&("test", "crates/a")), "{missing:?}");

    let deleted = delete_on(client, &repo.id, &main.commit_id, "crates/b/Cargo.toml").await;
    let evaluation = evaluated(client, &repo.id, &deleted.commit_id).await;
    let missing = pairs(&rule(&evaluation, "checks").missing);
    assert_eq!(missing, [("test", "crates/a")], "{missing:?}");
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

/// Waits for `check` over the repository's jobs.
async fn jobs_until(
    client: &Client,
    repo: &str,
    check: impl Fn(&[v1::Job]) -> bool,
) -> Vec<v1::Job> {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let found = jobs(client, repo).await;
        if check(&found) {
            return found;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the jobs never got there: {found:#?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// 18.
#[tokio::test(flavor = "multi_thread")]
async fn a_proposal_asks_only_for_the_missing_target() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(&daemon, &repo, "crates/*/Cargo.toml").await;
    let key = trusted_key(client).await;
    let change = commit_on(
        client,
        &repo.id,
        &main.commit_id,
        &[("crates/a/lib.rs", "pub fn a() -> u8 { 3 }\n")],
    )
    .await;
    pass(
        client,
        &repo.id,
        &change.tree_id,
        "test",
        Some("crates/a"),
        &key,
    )
    .await;
    client
        .transition_change(TransitionChangeRequest {
            repo: repo.id.clone(),
            revision: change.commit_id.clone(),
            to: v1::LifecycleState::Proposed.into(),
            actor: v1::TransitionActor::Agent.into(),
            ..TransitionChangeRequest::default()
        })
        .await
        .unwrap();
    let found = jobs_until(client, &repo.id, |jobs| !jobs.is_empty()).await;
    assert_eq!(found.len(), 1, "{found:#?}");
    let job = client
        .get_job(GetJobRequest {
            repo: repo.id.clone(),
            job_id: found[0].job_id.clone(),
        })
        .await
        .unwrap()
        .job
        .unwrap();
    let spec = job.spec.unwrap();
    assert_eq!(spec.kinds, ["test"]);
    assert_eq!(spec.targets, ["crates/b"]);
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

/// Waits until `check` holds for the repository's newest batch.
async fn batch_until(
    client: &Client,
    repo: &str,
    check: impl Fn(&v1::LandingBatch) -> bool,
) -> v1::LandingBatch {
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    loop {
        let batches = client
            .list_batches(
                v1::ListBatchesRequest {
                    repo: repo.to_owned(),
                    ..v1::ListBatchesRequest::default()
                },
                1,
            )
            .await
            .unwrap();
        if let Some(batch) = batches.items.into_iter().next()
            && check(&batch)
        {
            return batch;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the batch never got there"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The `checks` rule of a landed change's tested evaluation.
fn checks(landing: &v1::Landing) -> &v1::PolicyRuleResult {
    rule(
        landing.changes[0].tested_evaluation.as_ref().unwrap(),
        "checks",
    )
}

/// A change on `main` with passes for each of `targets` on its own tree,
/// proposed and queued; returns the change.
async fn queue(
    client: &Client,
    repo: &str,
    on: &str,
    files: &[(&str, &str)],
    targets: &[&str],
    key: &SigningKey,
) -> v1::Change {
    let change = commit_on(client, repo, on, files).await;
    for target in targets {
        pass(client, repo, &change.tree_id, "test", Some(target), key).await;
    }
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
    change
}

/// Each claimed job's kind and targets.
type Recorded = Arc<Mutex<Vec<(String, Vec<String>)>>>;

/// The in-test executor: claims `test` jobs and signs `pass` for each
/// requested target, recording each job's kind and targets.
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
                            name: "targets-executor".to_owned(),
                            version: "1".to_owned(),
                            kinds: vec!["test".to_owned()],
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
                let kind = spec.kinds.first().cloned().unwrap_or_default();
                seen.lock()
                    .unwrap()
                    .push((kind.clone(), spec.targets.clone()));
                let targets: Vec<Option<&str>> = if spec.targets.is_empty() {
                    vec![None]
                } else {
                    spec.targets.iter().map(|t| Some(t.as_str())).collect()
                };
                let evidence = targets
                    .into_iter()
                    .map(|target| signed(&kind, Verdict::Pass, target, &spec.tree_id, &key))
                    .collect();
                let _ = client
                    .complete_job(CompleteJobRequest {
                        job_id: job.job_id.clone(),
                        claim_token: response.claim_token.clone(),
                        outcome: JobOutcome::Done.into(),
                        evidence,
                        usage: None,
                        message: String::new(),
                    })
                    .await;
            }
        });
        Executor { stop, jobs, task }
    }

    fn jobs(&self) -> Vec<(String, Vec<String>)> {
        self.jobs.lock().unwrap().clone()
    }

    async fn stop(self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.task.await;
    }
}

// 19.
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_asks_for_each_target_once() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(&daemon, &repo, "crates/*/Cargo.toml").await;
    let key = trusted_key(client).await;
    let executor = Executor::start(client, trusted_key(client).await);
    let a = queue(
        client,
        &repo.id,
        &main.commit_id,
        &[("crates/a/lib.rs", "pub fn a() -> u8 { 4 }\n")],
        &["crates/a", "crates/b"],
        &key,
    )
    .await;
    let b = queue(
        client,
        &repo.id,
        &main.commit_id,
        &[("crates/b/lib.rs", "pub fn b() -> u8 { 4 }\n")],
        &["crates/a", "crates/b"],
        &key,
    )
    .await;
    let first = finished(client, &repo.id, &a.change_id).await;
    let second = finished(client, &repo.id, &b.change_id).await;
    assert_eq!(first.outcome(), Outcome::Landed, "{first:#?}");
    assert_eq!(second.outcome(), Outcome::Landed, "{second:#?}");
    let seen = executor.jobs();
    assert_eq!(seen.len(), 1, "{seen:#?}");
    assert_eq!(seen[0].0, "test");
    assert_eq!(seen[0].1, ["crates/a", "crates/b"]);
    let batch = batch_until(client, &repo.id, |batch| {
        batch.outcome() == v1::BatchOutcome::Landed
    })
    .await;
    let trial = batch
        .trials
        .iter()
        .find(|trial| trial.result() == v1::TrialResult::Passed)
        .expect("a passing trial");
    assert_eq!(trial.job_ids.len(), 1, "{trial:#?}");
    for landing in [&first, &second] {
        let checks = checks(landing);
        assert_eq!(checks.status(), v1::PolicyRuleStatus::Satisfied);
        assert_eq!(checks.evidence_ids.len(), 2, "{checks:#?}");
    }
    executor.stop().await;
}

// 20.
#[tokio::test(flavor = "multi_thread")]
async fn simulation_judges_targets_under_each_policy() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(&daemon, &repo, "crates/*/Cargo.toml").await;
    let key = trusted_key(client).await;
    let executor = Executor::start(client, trusted_key(client).await);
    let a = queue(
        client,
        &repo.id,
        &main.commit_id,
        &[("crates/a/lib.rs", "pub fn a() -> u8 { 5 }\n")],
        &["crates/a", "crates/b"],
        &key,
    )
    .await;
    let b = queue(
        client,
        &repo.id,
        &main.commit_id,
        &[("crates/b/lib.rs", "pub fn b() -> u8 { 5 }\n")],
        &["crates/a", "crates/b"],
        &key,
    )
    .await;
    let first = finished(client, &repo.id, &a.change_id).await;
    let second = finished(client, &repo.id, &b.change_id).await;
    assert_eq!(first.outcome(), Outcome::Landed, "{first:#?}");
    assert_eq!(second.outcome(), Outcome::Landed, "{second:#?}");
    executor.stop().await;

    // The proposed policy checks only crates/a, and trusts no evidence, so
    // its missing pairs name exactly the targets it requires. The baseline
    // is the destination's policy, which trusts alice and requires both.
    let proposed = policy("crates/a/Cargo.toml").replace(
        "actors = [\"executor\"]",
        "actors = [\"executor\"]\nwhen = 'false'",
    );
    let response = client
        .simulate_policy(SimulatePolicyRequest {
            repo: repo.id.clone(),
            policy: proposed.as_bytes().to_vec(),
            include_evaluations: true,
            ..SimulatePolicyRequest::default()
        })
        .await
        .unwrap();
    for change in [&a, &b] {
        let landing = response
            .landings
            .iter()
            .find(|landing| landing.change_id == change.change_id)
            .unwrap_or_else(|| panic!("no landing for {}: {response:#?}", change.change_id));
        let evaluation = landing.evaluation.as_ref().unwrap();
        let checks = rule(evaluation, "checks");
        assert_eq!(
            pairs(&checks.missing),
            [("test", "crates/a")],
            "{checks:#?}"
        );
        assert!(
            checks.missing.iter().all(|need| need.target != "crates/b"),
            "{checks:#?}"
        );
        let baseline = landing.baseline_evaluation.as_ref().unwrap();
        assert_eq!(baseline.decision(), PolicyDecision::Allow, "{baseline:#?}");
    }
}
