//! R3.15's tests 17 to 20: a batch takes a named kind's verdict from a
//! member's submitted tree when the batch left the member's files, and the
//! rule's `unchanged` files, as they were, and asks the executor for the
//! rest.
//!
//! An in-test executor claims `lint` and `test` jobs through the API with
//! alice's executor key, which the test policy trusts, and signs `pass` for
//! the job's kind.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reef_api::v1::{
    self, AddEvidenceRequest, ClaimJobRequest, CompleteJobRequest, CreateIdentityRequest,
    EditFilesRequest, ExecutorInfo, FileEdit, GetLandingRequest, IdentityKind as Kind, JobOutcome,
    LandChangeRequest, LandingOutcome as Outcome, ListBatchesRequest, SignedEvidence,
    TransitionChangeRequest, edit_files_request, file_edit,
};
use reef_daemon::client::Client;
use reef_daemon::testing::{SyntheticRepo, TestDaemon, no_automatic_snapshots};
use reef_evidence::session::Actor;
use reef_evidence::{Claim, Outcome as Verdict, SigningKey, TreeDigest};
use reef_testing::synth::Preset;
use serde_json::Map;

/// `main`'s policy: `lint` and `test` from alice's executor keys, batches of
/// two, and `extra`.
fn policy(extra: &str) -> String {
    format!(
        r#"
version = 1

[owners]
identities = ["alice"]

[attestors.local]
identities = ["alice"]
actors = ["executor"]

[[require]]
name = "checks"
kinds = ["lint", "test"]
attestors = ["local"]

[landing]
batch_max = 2
batch_wait = "1m"
{extra}
"#
    )
}

const TRANSFER: &str = r#"
[[transfer]]
name = "cheap"
kinds = ["lint"]
unchanged = ["lint.toml"]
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
) -> SignedEvidence {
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
    SignedEvidence {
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

/// `main` with the policy on a base commit; alice exists.
async fn setup(daemon: &TestDaemon, repo: &SyntheticRepo, policy: &str) -> v1::Change {
    let client = &daemon.client;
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
    bookmark(repo, "main", &main.commit_id).await;
    main
}

/// A change on `on` writing `files`, with passing `lint` and `test`
/// evidence on its own tree, proposed and queued for `main`; returns the
/// change and its `lint` object's id.
async fn queue(
    client: &Client,
    repo: &str,
    on: &str,
    files: &[(&str, &str)],
    key: &SigningKey,
) -> (v1::Change, String) {
    let change = commit_on(client, repo, on, files).await;
    let mut lint = String::new();
    for kind in ["lint", "test"] {
        let signed = signed(kind, Verdict::Pass, None, &change.tree_id, key);
        let response = client
            .add_evidence(AddEvidenceRequest {
                repo: repo.to_owned(),
                workspace: String::new(),
                envelope: signed.envelope,
                public_key: signed.public_key,
                revision: String::new(),
            })
            .await
            .unwrap();
        if kind == "lint" {
            lint = response.evidence.unwrap().evidence_id;
        }
    }
    // An agent's, so `batch_wait` fills the batch: an anonymous request is
    // a person's and does not wait to fill (R3.21).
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
    (change, lint)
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
                ListBatchesRequest {
                    repo: repo.to_owned(),
                    ..ListBatchesRequest::default()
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
    landing.changes[0]
        .tested_evaluation
        .as_ref()
        .unwrap()
        .rules
        .iter()
        .find(|rule| rule.name == "checks")
        .unwrap()
}

/// The in-test executor: claims `lint` and `test` jobs and signs `pass` for
/// the job's kind, counting each kind it claimed.
struct Executor {
    stop: Arc<AtomicBool>,
    jobs: Arc<Mutex<BTreeMap<String, usize>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Executor {
    fn start(client: &Client, key: SigningKey) -> Executor {
        let stop = Arc::new(AtomicBool::new(false));
        let jobs = Arc::new(Mutex::new(BTreeMap::new()));
        let client = client.clone();
        let (stopping, count) = (Arc::clone(&stop), Arc::clone(&jobs));
        let task = tokio::spawn(async move {
            while !stopping.load(Ordering::SeqCst) {
                let Ok(response) = client
                    .claim_job(ClaimJobRequest {
                        executor: Some(ExecutorInfo {
                            name: "transfer-executor".to_owned(),
                            version: "1".to_owned(),
                            kinds: vec!["lint".to_owned(), "test".to_owned()],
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
                *count.lock().unwrap().entry(kind.clone()).or_insert(0) += 1;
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

    fn jobs(&self, kind: &str) -> usize {
        self.jobs
            .lock()
            .unwrap()
            .get(kind)
            .copied()
            .unwrap_or_default()
    }

    async fn stop(self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.task.await;
    }
}

// 17.
#[tokio::test(flavor = "multi_thread")]
async fn lint_transfers_when_the_paths_are_unchanged() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(&daemon, &repo, &policy(TRANSFER)).await;
    let key = trusted_key(client).await;
    let executor = Executor::start(client, trusted_key(client).await);
    let (a, lint) = queue(client, &repo.id, &main.commit_id, &[("a.txt", "a\n")], &key).await;
    let (b, b_lint) = queue(client, &repo.id, &main.commit_id, &[("b.txt", "b\n")], &key).await;
    let first = finished(client, &repo.id, &a.change_id).await;
    let second = finished(client, &repo.id, &b.change_id).await;
    assert_eq!(first.outcome(), Outcome::Landed, "{first:#?}");
    assert_eq!(second.outcome(), Outcome::Landed, "{second:#?}");
    assert_eq!(executor.jobs("lint"), 0);
    assert_eq!(executor.jobs("test"), 1);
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
    for (landing, change, lint) in [(&first, &a, &lint), (&second, &b, &b_lint)] {
        let checks = checks(landing);
        assert_eq!(checks.status(), v1::PolicyRuleStatus::Satisfied);
        assert_eq!(checks.transferred.len(), 1, "{checks:#?}");
        let pair = &checks.transferred[0];
        assert_eq!(pair.kind, "lint");
        assert_eq!(pair.rule, "cheap");
        assert_eq!(pair.tree_id, change.tree_id);
        assert_eq!(pair.evidence_id, *lint);
        let mut on_head = 0;
        for id in &checks.evidence_ids {
            let evidence = client
                .get_evidence(&repo.id, id)
                .await
                .unwrap()
                .evidence
                .unwrap();
            if evidence.tree_id == trial.tree_id && evidence.kind == "test" {
                on_head += 1;
            }
        }
        assert_eq!(on_head, 1, "{checks:#?}");
    }
    executor.stop().await;
}

// 18.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_both_changed_is_tested_again() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(&daemon, &repo, &policy(TRANSFER)).await;
    let key = trusted_key(client).await;
    let executor = Executor::start(client, trusted_key(client).await);
    let ten = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n";
    let base = commit_on(client, &repo.id, &main.commit_id, &[("f.txt", ten)]).await;
    bookmark(&repo, "main", &base.commit_id).await;
    let (c, _) = queue(
        client,
        &repo.id,
        &base.commit_id,
        &[("f.txt", "one\n2\n3\n4\n5\n6\n7\n8\n9\n10\n")],
        &key,
    )
    .await;
    let (d, _) = queue(
        client,
        &repo.id,
        &base.commit_id,
        &[("f.txt", "1\n2\n3\n4\n5\n6\n7\n8\n9\nten\n")],
        &key,
    )
    .await;
    let first = finished(client, &repo.id, &c.change_id).await;
    let second = finished(client, &repo.id, &d.change_id).await;
    assert_eq!(first.outcome(), Outcome::Landed, "{first:#?}");
    assert_eq!(second.outcome(), Outcome::Landed, "{second:#?}");
    assert_eq!(executor.jobs("lint"), 1);
    assert_eq!(executor.jobs("test"), 1);
    assert_eq!(checks(&first).transferred, Vec::new());
    assert_eq!(checks(&second).transferred, Vec::new());
    executor.stop().await;
}

// 19.
#[tokio::test(flavor = "multi_thread")]
async fn an_unchanged_path_moved_tests_again() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(&daemon, &repo, &policy(TRANSFER)).await;
    let key = trusted_key(client).await;
    let executor = Executor::start(client, trusted_key(client).await);
    let (a, _) = queue(client, &repo.id, &main.commit_id, &[("a.txt", "a\n")], &key).await;
    let (b, lint) = queue(
        client,
        &repo.id,
        &main.commit_id,
        &[("lint.toml", "ignore = []\n")],
        &key,
    )
    .await;
    let first = finished(client, &repo.id, &a.change_id).await;
    let second = finished(client, &repo.id, &b.change_id).await;
    assert_eq!(first.outcome(), Outcome::Landed, "{first:#?}");
    assert_eq!(second.outcome(), Outcome::Landed, "{second:#?}");
    assert_eq!(executor.jobs("lint"), 1);
    assert_eq!(checks(&first).transferred, Vec::new());
    // A's lint.toml differs from the head tree's, so A transfers nothing and
    // the batch asks for lint. B's lint could have transferred, but the job's
    // verdict on the tested tree arrived first and a verdict there always
    // wins, so B records no transfer either: it is satisfied by the tested
    // tree's object, not its own.
    let batch = batch_until(client, &repo.id, |batch| {
        batch.outcome() == v1::BatchOutcome::Landed
    })
    .await;
    let trial = batch
        .trials
        .iter()
        .find(|trial| trial.result() == v1::TrialResult::Passed)
        .expect("a passing trial");
    let checks = checks(&second);
    assert_eq!(checks.status(), v1::PolicyRuleStatus::Satisfied);
    assert_eq!(checks.transferred, Vec::new());
    assert!(!checks.evidence_ids.contains(&lint));
    let mut on_head = 0;
    for id in &checks.evidence_ids {
        let evidence = client
            .get_evidence(&repo.id, id)
            .await
            .unwrap()
            .evidence
            .unwrap();
        if evidence.tree_id == trial.tree_id && evidence.kind == "lint" {
            on_head += 1;
        }
    }
    assert_eq!(on_head, 1, "{checks:#?}");
    executor.stop().await;
}

// 20.
#[tokio::test(flavor = "multi_thread")]
async fn without_a_rule_everything_is_tested_again() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(&daemon, &repo, &policy("")).await;
    let key = trusted_key(client).await;
    let executor = Executor::start(client, trusted_key(client).await);
    let (a, _) = queue(client, &repo.id, &main.commit_id, &[("a.txt", "a\n")], &key).await;
    let (b, _) = queue(client, &repo.id, &main.commit_id, &[("b.txt", "b\n")], &key).await;
    let first = finished(client, &repo.id, &a.change_id).await;
    let second = finished(client, &repo.id, &b.change_id).await;
    assert_eq!(first.outcome(), Outcome::Landed, "{first:#?}");
    assert_eq!(second.outcome(), Outcome::Landed, "{second:#?}");
    assert_eq!(executor.jobs("lint"), 1);
    assert_eq!(executor.jobs("test"), 1);
    assert_eq!(checks(&first).transferred, Vec::new());
    assert_eq!(checks(&second).transferred, Vec::new());
    executor.stop().await;
}
