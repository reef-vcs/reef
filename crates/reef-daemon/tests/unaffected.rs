//! R3.18's tests 18 to 29: the daemon offers trees related to the one it
//! judges, the symbol index cross-checks what a change reaches, and the
//! evaluator reuses a trusted pass for each target the change cannot affect.
//!
//! The scene is a workspace of three crates: `a` defines `parse`, `b`
//! defines `helper_b`, and `c` calls `helper_b` directly and `parse` only
//! inside `assert_eq!`, which the tags index does not record.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use prost::Message as _;
use reef_api::v1::{
    self, AddEvidenceRequest, AutomaticState, ClaimJobRequest, CompleteJobRequest,
    CreateIdentityRequest, EditFilesRequest, ExecutorInfo, FileEdit, GetJobRequest,
    IdentityKind as Kind, IndexSymbolsRequest, JobOutcome, ListJobsRequest, ScipDocument, ScipTool,
    SignedEvidence, TransitionChangeRequest, UploadScipDocumentsRequest, edit_files_request,
    file_edit,
};
use reef_daemon::client::Client;
use reef_daemon::testing::{SyntheticRepo, TestDaemon, no_automatic_snapshots};
use reef_evidence::session::Actor;
use reef_evidence::{Claim, Outcome as Verdict, SigningKey, TreeDigest};
use reef_symbols::scip::proto as scip;
use reef_testing::synth::Preset;
use serde_json::Map;

/// `main`'s policy: `test` per crate, from alice's executor keys, reusing an
/// unaffected target's pass from a related tree. `extra` goes into the
/// `[[transfer]]` rule, keys before `[transfer.uses]`; `landing` is the
/// `[landing]` table's body.
fn policy(extra: &str, landing: &str) -> String {
    format!(
        r#"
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
{extra}
[landing]
{landing}
"#
    )
}

/// The rule's `uses` table: every crate depends on nothing.
const NO_DEPS: &str = r#"
[transfer.uses]
"crates/*" = []
"#;

/// The rule's `uses` table: `c` depends on `a`.
const C_USES_A: &str = r#"
[transfer.uses]
"crates/*" = []
"crates/c" = ["crates/a"]
"#;

/// `unchanged` names the lock file; every crate depends on nothing.
const UNCHANGED: &str = r#"
unchanged = ["Cargo.lock"]

[transfer.uses]
"crates/*" = []
"#;

/// A destination that lands what is proposed once its evidence is in.
const AUTOMATIC: &str = "automatic = true\nbatch_max = 2\nbatch_wait = \"1m\"";

/// A destination a client lands with `reef land`, in batches of two.
const LAND: &str = "batch_max = 2\nbatch_wait = \"1m\"";

/// [`LAND`] with no wait to fill a batch.
const LAND_NOW: &str = "batch_max = 2\nbatch_wait = \"0s\"";

async fn fixture() -> (TestDaemon, SyntheticRepo) {
    let (daemon, repo) = TestDaemon::with_synthetic_repo_and(Preset::Small, |config| {
        no_automatic_snapshots(config);
        config.file.history.enabled = false;
    })
    .await;
    daemon.handle.state().manager.scheduler().pause_watcher();
    (daemon, repo)
}

async fn fixture_without_symbols() -> (TestDaemon, SyntheticRepo) {
    let (daemon, repo) = TestDaemon::with_synthetic_repo_and(Preset::Small, |config| {
        no_automatic_snapshots(config);
        config.file.history.enabled = false;
        config.file.symbols.enabled = false;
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

/// A merge of `parents` with their merged tree, outside the daemon.
fn merge_commit(root: &std::path::Path, parents: &[String]) -> String {
    use jj_lib::backend::CommitId;
    use jj_lib::default_backend_factories::{
        default_backend_factories, default_working_copy_factories,
    };
    use jj_lib::object_id::ObjectId as _;
    use jj_lib::repo::Repo as _;
    let settings = reef_daemon::testing::test_settings();
    let workspace = jj_lib::default_backend_factories::default_workspace_loader_factory()
        .create(root)
        .unwrap()
        .load(
            &settings,
            &default_backend_factories(),
            &default_working_copy_factories(),
        )
        .unwrap();
    let repo = pollster::block_on(workspace.repo_loader().load_at_head(None)).unwrap();
    let ids: Vec<CommitId> = parents
        .iter()
        .map(|id| CommitId::try_from_hex(id).unwrap())
        .collect();
    let commits: Vec<_> = ids
        .iter()
        .map(|id| repo.store().get_commit(id).unwrap())
        .collect();
    let tree =
        pollster::block_on(jj_lib::rewrite::merge_commit_trees(repo.as_ref(), &commits)).unwrap();
    let mut tx = repo.start_transaction();
    let merge = pollster::block_on(
        tx.repo_mut()
            .new_commit(ids, tree)
            .set_description("merge the branch")
            .write(),
    )
    .unwrap();
    pollster::block_on(tx.commit("merge")).unwrap();
    merge.id().hex()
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

/// Adds a verdict of `kind` on `tree` for `target`, and returns its id.
async fn add(
    client: &Client,
    repo: &str,
    tree: &str,
    kind: &str,
    target: Option<&str>,
    verdict: Verdict,
    key: &SigningKey,
) -> String {
    let signed = signed(kind, verdict, target, tree, key);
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

async fn pass(
    client: &Client,
    repo: &str,
    tree: &str,
    kind: &str,
    target: Option<&str>,
    key: &SigningKey,
) -> String {
    add(client, repo, tree, kind, target, Verdict::Pass, key).await
}

async fn fail(
    client: &Client,
    repo: &str,
    tree: &str,
    kind: &str,
    target: Option<&str>,
    key: &SigningKey,
) -> String {
    add(client, repo, tree, kind, target, Verdict::Fail, key).await
}

const FILES: [(&str, &str); 7] = [
    ("crates/a/Cargo.toml", "[package]\nname = \"a\"\n"),
    (
        "crates/a/src/lib.rs",
        "pub fn parse(text: &str) -> u8 { text.len() as u8 }\npub fn other() -> u8 { 0 }\n",
    ),
    ("crates/b/Cargo.toml", "[package]\nname = \"b\"\n"),
    ("crates/b/src/lib.rs", "pub fn helper_b() -> u8 { 2 }\n"),
    ("crates/c/Cargo.toml", "[package]\nname = \"c\"\n"),
    (
        "crates/c/src/lib.rs",
        "pub fn c() -> u8 { b::helper_b() }\n",
    ),
    (
        "crates/c/tests/t.rs",
        "fn t() { assert_eq!(a::parse(\"x\"), 1); }\n",
    ),
];

/// The `test` pass ids on `main`'s tree, in `TARGETS` order.
type Passes = Vec<String>;

const TARGETS: [&str; 3] = ["crates/a", "crates/b", "crates/c"];

/// `main` with the three crates and the policy; alice exists, and each
/// target of `main`'s tree has a passing `test` from her executor key.
async fn setup(daemon: &TestDaemon, repo: &SyntheticRepo) -> (v1::Change, SigningKey, Passes) {
    setup_with(daemon, repo, NO_DEPS, AUTOMATIC).await
}

/// [`setup`] with `extra` after the rule and `landing` in `[landing]`.
async fn setup_with(
    daemon: &TestDaemon,
    repo: &SyntheticRepo,
    extra: &str,
    landing: &str,
) -> (v1::Change, SigningKey, Passes) {
    let client = &daemon.client;
    client
        .create_identity(CreateIdentityRequest {
            name: "alice".to_owned(),
            kind: Kind::Person.into(),
            ..CreateIdentityRequest::default()
        })
        .await
        .unwrap();
    let text = policy(extra, landing);
    let mut files = FILES.to_vec();
    files.push(("README.md", "base\n"));
    files.push(("reef-policy.toml", text.as_str()));
    let main = commit_on(client, &repo.id, "root()", &files).await;
    bookmark(repo, "main", &main.commit_id).await;
    let key = trusted_key(client).await;
    let mut passes = Vec::new();
    for target in TARGETS {
        passes.push(pass(client, &repo.id, &main.tree_id, "test", Some(target), &key).await);
    }
    (main, key, passes)
}

/// Proposes `change` as an agent, so the automatic service fills a batch.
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

/// `change`'s automatic status, if the daemon reports one.
async fn status(client: &Client, repo: &str, change: &v1::Change) -> Option<v1::AutomaticStatus> {
    client
        .list_proposals(
            v1::ListProposalsRequest {
                repo: repo.to_owned(),
                changes: vec![change.change_id.clone()],
                ..v1::ListProposalsRequest::default()
            },
            10,
        )
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|entry| entry.change_id == change.change_id)
        .and_then(|entry| entry.automatic)
}

/// Waits until `change`'s status is `state`, and returns it.
async fn status_until(
    client: &Client,
    repo: &str,
    change: &v1::Change,
    state: AutomaticState,
) -> v1::AutomaticStatus {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        let found = status(client, repo, change).await;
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

/// Waits until `change`'s status has been judged again after `previous`,
/// and returns it.
async fn rejudged(
    client: &Client,
    repo: &str,
    change: &v1::Change,
    previous: &v1::AutomaticStatus,
) -> v1::AutomaticStatus {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        let found = status(client, repo, change).await;
        if let Some(found) = &found
            && found.evaluated_at != previous.evaluated_at
        {
            return found.clone();
        }
        assert!(
            std::time::Instant::now() < deadline,
            "{} was not judged again: {found:#?}",
            change.change_id
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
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

/// The `test` targets the executor was asked for, one list per job.
async fn asked_for(client: &Client, repo: &str, job_ids: &[String]) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    for id in job_ids {
        let job = client
            .get_job(GetJobRequest {
                repo: repo.to_owned(),
                job_id: id.clone(),
            })
            .await
            .unwrap()
            .job
            .unwrap();
        let spec = job.spec.unwrap();
        if spec.kinds == ["test"] {
            out.push(spec.targets);
        }
    }
    out
}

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

/// Each reused pair of a rule: kind, target, where it came from, and the
/// commit the object is on.
fn reused(rule: &v1::PolicyRuleResult) -> Vec<(&str, &str, &str, &str)> {
    rule.transferred
        .iter()
        .map(|pair| {
            (
                pair.kind.as_str(),
                pair.target.as_str(),
                pair.from.as_str(),
                pair.commit_id.as_str(),
            )
        })
        .collect()
}

/// The `kind` selection of `tree`'s entry with `relation`.
fn selection<'a>(
    evaluation: &'a v1::PolicyEvaluation,
    relation: &str,
    kind: &str,
) -> &'a v1::PolicySelection {
    let tree = evaluation
        .cached
        .iter()
        .find(|tree| tree.relation == relation)
        .unwrap_or_else(|| panic!("no {relation} tree: {evaluation:#?}"));
    tree.selections
        .iter()
        .find(|found| found.kind == kind)
        .unwrap_or_else(|| panic!("no {relation} selection for {kind}: {evaluation:#?}"))
}

fn pairs(needs: &[v1::PolicyEvidenceNeed]) -> Vec<(&str, &str)> {
    needs
        .iter()
        .map(|need| (need.kind.as_str(), need.target.as_str()))
        .collect()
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
            if landing.outcome() != v1::LandingOutcome::Queued {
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

/// A change on `on` with passes for `targets` on its own tree, proposed and
/// queued for `main`; returns the change.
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
    propose(client, repo, &change).await;
    let response = client
        .land_change(v1::LandChangeRequest {
            repo: repo.to_owned(),
            revision: change.commit_id.clone(),
            wait_ms: 0,
            actor: v1::TransitionActor::Agent.into(),
            ..v1::LandChangeRequest::default()
        })
        .await
        .unwrap();
    assert_eq!(
        response.landing.as_ref().unwrap().outcome(),
        v1::LandingOutcome::Queued,
        "{response:#?}"
    );
    change
}

/// The `checks` rule of a landed change's tested evaluation.
fn checks(landing: &v1::Landing) -> &v1::PolicyRuleResult {
    rule(
        landing.changes[0].tested_evaluation.as_ref().unwrap(),
        "checks",
    )
}

/// What the in-test executor saw: the kind, targets, tree and commit.
type Recorded = Arc<std::sync::Mutex<Vec<(String, Vec<String>, String, String)>>>;

/// The in-test executor: claims `test` jobs and signs `pass` for each
/// requested target, recording each job.
struct Executor {
    stop: Arc<AtomicBool>,
    jobs: Recorded,
    task: tokio::task::JoinHandle<()>,
}

impl Executor {
    fn start(client: &Client, key: SigningKey) -> Executor {
        let stop = Arc::new(AtomicBool::new(false));
        let jobs = Arc::new(std::sync::Mutex::new(Vec::new()));
        let client = client.clone();
        let (stopping, seen) = (Arc::clone(&stop), Arc::clone(&jobs));
        let task = tokio::spawn(async move {
            while !stopping.load(Ordering::SeqCst) {
                let Ok(response) = client
                    .claim_job(ClaimJobRequest {
                        executor: Some(ExecutorInfo {
                            name: "unaffected-executor".to_owned(),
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
                seen.lock().unwrap().push((
                    kind.clone(),
                    spec.targets.clone(),
                    spec.tree_id.clone(),
                    spec.commit_id.clone(),
                ));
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

    fn jobs(&self) -> Vec<(String, Vec<String>, String, String)> {
        self.jobs.lock().unwrap().clone()
    }

    async fn stop(self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.task.await;
    }
}

// 19.
#[tokio::test(flavor = "multi_thread")]
async fn a_proposal_asks_only_for_affected_targets() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let (main, _key, _passes) = setup(&daemon, &repo).await;
    let change = commit_on(
        client,
        &repo.id,
        &main.commit_id,
        &[(
            "crates/a/src/lib.rs",
            "pub fn parse(_text: &str) -> u8 { 1 }\n",
        )],
    )
    .await;
    propose(client, &repo.id, &change).await;
    let waiting = status_until(client, &repo.id, &change, AutomaticState::Waiting).await;
    let asked = asked_for(client, &repo.id, &waiting.job_ids).await;
    assert_eq!(asked, vec![vec!["crates/a".to_owned()]], "{waiting:#?}");

    let evaluation = evaluated(client, &repo.id, &change.commit_id).await;
    let checks = rule(&evaluation, "checks");
    assert_eq!(
        reused(checks)
            .into_iter()
            .map(|(kind, target, from, _)| (kind, target, from))
            .collect::<Vec<_>>(),
        [
            ("test", "crates/b", "unaffected"),
            ("test", "crates/c", "unaffected"),
        ],
        "{checks:#?}"
    );
    assert_eq!(checks.missing[0].target, "crates/a", "{checks:#?}");
    let parent = selection(&evaluation, "parent", "test");
    assert_eq!(parent.targets_total, 3);
    assert_eq!(parent.affected_total, 1);
    assert_eq!(parent.affected[0].target, "crates/a");
    assert_eq!(parent.affected[0].why, "path");
    assert_eq!(parent.affected[0].via, "crates/a/src/lib.rs");
    assert_eq!(parent.reused, 2);
    assert!(parent.full.is_empty(), "{parent:#?}");
}

// 20.
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_asks_only_for_affected_targets() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let (main, key, passes) = setup_with(&daemon, &repo, NO_DEPS, LAND).await;
    let executor = Executor::start(client, trusted_key(client).await);
    let first = queue(
        client,
        &repo.id,
        &main.commit_id,
        &[(
            "crates/a/src/lib.rs",
            "pub fn parse(t: &str) -> u8 { t.len() as u8 + 1 }\npub fn other() -> u8 { 0 }\n",
        )],
        &["crates/a"],
        &key,
    )
    .await;
    let second = queue(
        client,
        &repo.id,
        &main.commit_id,
        &[("crates/a/src/extra.rs", "// extra\n")],
        &["crates/a"],
        &key,
    )
    .await;
    let a = finished(client, &repo.id, &first.change_id).await;
    let b = finished(client, &repo.id, &second.change_id).await;
    assert_eq!(a.outcome(), v1::LandingOutcome::Landed, "{a:#?}");
    assert_eq!(b.outcome(), v1::LandingOutcome::Landed, "{b:#?}");
    let seen = executor.jobs();
    assert_eq!(seen.len(), 1, "{seen:#?}");
    assert_eq!(seen[0].0, "test");
    assert_eq!(seen[0].1, ["crates/a"]);
    assert!(
        !seen[0].3.is_empty() && seen[0].3 != first.commit_id && seen[0].3 != second.commit_id,
        "the trial commit, not a member's: {seen:#?}"
    );
    let landed = checks(&a);
    let reused: Vec<(&str, &str)> = reused(landed)
        .into_iter()
        .map(|(_, target, _, _)| (target, "unaffected"))
        .collect();
    assert_eq!(
        reused,
        [("crates/b", "unaffected"), ("crates/c", "unaffected")]
    );
    assert!(
        landed.evidence_ids.iter().any(|id| id == &passes[1]),
        "the reused pass is pinned: {landed:#?}"
    );
    assert!(
        landed.evidence_ids.iter().any(|id| id == &passes[2]),
        "the reused pass is pinned: {landed:#?}"
    );
    let batch = batch_until(client, &repo.id, |batch| {
        batch.outcome() == v1::BatchOutcome::Landed
    })
    .await;
    let trial = batch
        .trials
        .iter()
        .find(|trial| trial.result() == v1::TrialResult::Passed)
        .expect("a passing trial");
    assert!(!trial.commit_id.is_empty(), "{trial:#?}");
    assert_eq!(trial.job_ids.len(), 1, "{trial:#?}");
    executor.stop().await;
}

// 21.
#[tokio::test(flavor = "multi_thread")]
async fn without_the_index_the_full_set() {
    let (daemon, repo) = fixture_without_symbols().await;
    let client = &daemon.client;
    let (main, _key, _passes) = setup(&daemon, &repo).await;
    let change = commit_on(
        client,
        &repo.id,
        &main.commit_id,
        &[(
            "crates/a/src/lib.rs",
            "pub fn parse(t: &str) -> u8 { t.len() as u8 + 3 }\n",
        )],
    )
    .await;
    propose(client, &repo.id, &change).await;
    let waiting = status_until(client, &repo.id, &change, AutomaticState::Waiting).await;
    let mut asked = asked_for(client, &repo.id, &waiting.job_ids).await;
    asked.sort();
    assert_eq!(
        asked,
        vec![TARGETS.iter().map(|t| (*t).to_owned()).collect::<Vec<_>>()],
        "{waiting:#?}"
    );
    let evaluation = evaluated(client, &repo.id, &change.commit_id).await;
    let parent = selection(&evaluation, "parent", "test");
    assert_eq!(parent.full, "disabled", "{parent:#?}");
    assert_eq!(pairs(&rule(&evaluation, "checks").missing).len(), 3);

    // The index on, and no wait for it: an unindexed tree is the full set
    // too, and the word says why.
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    daemon.handle.state().policy.set_select_wait(Duration::ZERO);
    daemon
        .handle
        .state()
        .symbols
        .set_call_site_wait(Duration::ZERO);
    let (main, _key, _passes) = setup(&daemon, &repo).await;
    let change = commit_on(
        client,
        &repo.id,
        &main.commit_id,
        &[(
            "crates/a/src/lib.rs",
            "pub fn parse(t: &str) -> u8 { t.len() as u8 + 4 }\n",
        )],
    )
    .await;
    // Hold the change's index pass: with a zero wait the pass can finish
    // before the timeout polls, and the judgment would see it indexed.
    let (_reached, release) = daemon
        .handle
        .state()
        .symbols
        .hold_next_pass(repo.id.parse().unwrap())
        .unwrap();
    propose(client, &repo.id, &change).await;
    let waiting = status_until(client, &repo.id, &change, AutomaticState::Waiting).await;
    let mut asked = asked_for(client, &repo.id, &waiting.job_ids).await;
    asked.sort();
    assert_eq!(
        asked,
        vec![TARGETS.iter().map(|t| (*t).to_owned()).collect::<Vec<_>>()],
        "{waiting:#?}"
    );
    release.send(()).unwrap();
    // The word `not_indexed` is the policy's (its tests 5); here the
    // promise is the fallback: with no wait for the pass, every target is
    // asked for.
}

// 22.
#[tokio::test(flavor = "multi_thread")]
async fn a_recorded_call_adds_its_target() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let (main, _key, _passes) = setup(&daemon, &repo).await;
    let change = commit_on(
        client,
        &repo.id,
        &main.commit_id,
        &[("crates/b/src/lib.rs", "pub fn helper_b() -> u8 { 3 }\n")],
    )
    .await;
    propose(client, &repo.id, &change).await;
    let waiting = status_until(client, &repo.id, &change, AutomaticState::Waiting).await;
    let mut asked = asked_for(client, &repo.id, &waiting.job_ids).await;
    asked.sort();
    assert_eq!(
        asked,
        vec![vec!["crates/b".to_owned(), "crates/c".to_owned()]],
        "{waiting:#?}"
    );
    let evaluation = evaluated(client, &repo.id, &change.commit_id).await;
    let c = evaluation
        .cached
        .iter()
        .find(|tree| tree.relation == "parent")
        .and_then(|tree| tree.selections.iter().find(|s| s.kind == "test"))
        .unwrap();
    let caller = c
        .affected
        .iter()
        .find(|target| target.target == "crates/c")
        .unwrap_or_else(|| panic!("crates/c is not affected: {c:#?}"));
    assert_eq!(caller.why, "calls");
    assert_eq!(caller.via, "helper_b");
    let diagnostic = evaluation
        .diagnostics
        .iter()
        .find(|d| d.field == "uses")
        .unwrap_or_else(|| panic!("no uses diagnostic: {evaluation:#?}"));
    for word in ["crates/c", "helper_b", "crates/b"] {
        assert!(diagnostic.message.contains(word), "{diagnostic:#?}");
    }
}

// 23.
#[tokio::test(flavor = "multi_thread")]
async fn uses_catches_what_calls_miss() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let (main, _key, _passes) = setup_with(&daemon, &repo, C_USES_A, AUTOMATIC).await;
    let change = commit_on(
        client,
        &repo.id,
        &main.commit_id,
        &[(
            "crates/a/src/lib.rs",
            "pub fn parse(t: &str) -> u8 { t.len() as u8 + 5 }\n",
        )],
    )
    .await;
    propose(client, &repo.id, &change).await;
    let waiting = status_until(client, &repo.id, &change, AutomaticState::Waiting).await;
    let mut asked = asked_for(client, &repo.id, &waiting.job_ids).await;
    asked.sort();
    assert_eq!(
        asked,
        vec![vec!["crates/a".to_owned(), "crates/c".to_owned()]],
        "{waiting:#?}"
    );

    // Without the edge, the call inside `assert_eq!` is not recorded: only
    // `crates/a` is asked for, and a failure on `c` is a missed dependency.
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let (main, key, _passes) = setup(&daemon, &repo).await;
    let change = commit_on(
        client,
        &repo.id,
        &main.commit_id,
        &[(
            "crates/a/src/lib.rs",
            "pub fn parse(t: &str) -> u8 { t.len() as u8 + 6 }\n",
        )],
    )
    .await;
    propose(client, &repo.id, &change).await;
    let waiting = status_until(client, &repo.id, &change, AutomaticState::Waiting).await;
    let asked = asked_for(client, &repo.id, &waiting.job_ids).await;
    assert_eq!(asked, vec![vec!["crates/a".to_owned()]], "{waiting:#?}");
    fail(
        client,
        &repo.id,
        &change.tree_id,
        "test",
        Some("crates/c"),
        &key,
    )
    .await;
    let evaluation = evaluated(client, &repo.id, &change.commit_id).await;
    let missed = evaluation
        .diagnostics
        .iter()
        .find(|d| d.field == "uses" && d.message.contains("found it unaffected"))
        .unwrap_or_else(|| panic!("no missed diagnostic: {evaluation:#?}"));
    for word in ["crates/c", "parent"] {
        assert!(missed.message.contains(word), "{missed:#?}");
    }
}

// 24.
#[tokio::test(flavor = "multi_thread")]
async fn shared_files_ask_for_everything() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let (main, _key, _passes) = setup_with(&daemon, &repo, UNCHANGED, AUTOMATIC).await;
    let lock = commit_on(
        client,
        &repo.id,
        &main.commit_id,
        &[("Cargo.lock", "# lock\n")],
    )
    .await;
    propose(client, &repo.id, &lock).await;
    let waiting = status_until(client, &repo.id, &lock, AutomaticState::Waiting).await;
    let mut asked = asked_for(client, &repo.id, &waiting.job_ids).await;
    asked.sort();
    assert_eq!(
        asked,
        vec![TARGETS.iter().map(|t| (*t).to_owned()).collect::<Vec<_>>()],
        "{waiting:#?}"
    );
    let evaluation = evaluated(client, &repo.id, &lock.commit_id).await;
    let parent = selection(&evaluation, "parent", "test");
    assert_eq!(parent.full, "unchanged", "{parent:#?}");
    assert_eq!(parent.path, "Cargo.lock");

    // A path in no target is the full set too.
    let other = commit_on(
        client,
        &repo.id,
        &main.commit_id,
        &[("scripts/x.sh", "#!/bin/sh\n")],
    )
    .await;
    let evaluation = evaluated(client, &repo.id, &other.commit_id).await;
    let parent = selection(&evaluation, "parent", "test");
    assert_eq!(parent.full, "outside", "{parent:#?}");
    assert_eq!(parent.path, "scripts/x.sh");
}

// 25.
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_reuses_from_its_members() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let (main, key, _passes) = setup_with(&daemon, &repo, NO_DEPS, LAND).await;
    let executor = Executor::start(client, trusted_key(client).await);
    let a = queue(
        client,
        &repo.id,
        &main.commit_id,
        &[(
            "crates/a/src/lib.rs",
            "pub fn parse(t: &str) -> u8 { t.len() as u8 + 7 }\n",
        )],
        &["crates/a"],
        &key,
    )
    .await;
    let b = queue(
        client,
        &repo.id,
        &main.commit_id,
        &[("crates/b/src/extra.rs", "// extra\n")],
        &["crates/b"],
        &key,
    )
    .await;
    let first = finished(client, &repo.id, &a.change_id).await;
    let second = finished(client, &repo.id, &b.change_id).await;
    assert_eq!(first.outcome(), v1::LandingOutcome::Landed, "{first:#?}");
    assert_eq!(second.outcome(), v1::LandingOutcome::Landed, "{second:#?}");
    let seen = executor.jobs();
    assert!(
        seen.is_empty(),
        "the tested tree is asked for nothing: {seen:#?}"
    );
    let landed = checks(&first);
    let reused = reused(landed);
    let relation = |target: &str| {
        reused
            .iter()
            .find_map(|(_, found, _, commit)| (*found == target).then_some(*commit))
            .unwrap_or_else(|| panic!("{target} is not reused: {landed:#?}"))
    };
    assert!(
        !relation("crates/a").is_empty() && relation("crates/a") == a.commit_id,
        "a from member 1's tree: {landed:#?}"
    );
    assert!(
        !relation("crates/b").is_empty() && relation("crates/b") == b.commit_id,
        "b from member 2's tree: {landed:#?}"
    );
    let tree = landed
        .transferred
        .iter()
        .find(|pair| pair.target == "crates/a")
        .unwrap();
    assert_eq!(tree.relation, "member", "{tree:#?}");
    let parent_pair = landed
        .transferred
        .iter()
        .find(|pair| pair.target == "crates/c")
        .unwrap();
    assert_eq!(parent_pair.relation, "parent", "{parent_pair:#?}");
    executor.stop().await;
}

// 26.
#[expect(
    clippy::too_many_lines,
    reason = "two landings, then the third proposal and the older operation"
)]
#[tokio::test(flavor = "multi_thread")]
async fn the_destinations_landed_heads_are_offered() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let (main, key, _passes) = setup_with(&daemon, &repo, NO_DEPS, LAND_NOW).await;
    let executor = Executor::start(client, trusted_key(client).await);
    let first = queue(
        client,
        &repo.id,
        &main.commit_id,
        &[(
            "crates/a/src/lib.rs",
            "pub fn parse(t: &str) -> u8 { t.len() as u8 + 8 }\n",
        )],
        &["crates/a"],
        &key,
    )
    .await;
    let one = finished(client, &repo.id, &first.change_id).await;
    assert_eq!(one.outcome(), v1::LandingOutcome::Landed, "{one:#?}");
    let head1 = one.changes[0].landed_commit_id.clone();
    let head1_tree = one.changes[0].landed_tree_id.clone();
    // The landing ran only `crates/a`: `c` was reused, so its pass stayed
    // on `main`'s tree. A run of `c` on the landed head stands in for the
    // pass a later landing reads from it.
    for target in ["crates/b", "crates/c"] {
        pass(client, &repo.id, &head1_tree, "test", Some(target), &key).await;
    }

    let second = queue(
        client,
        &repo.id,
        &head1,
        &[(
            "crates/a/src/lib.rs",
            "pub fn parse(t: &str) -> u8 { t.len() as u8 + 9 }\n",
        )],
        &["crates/a"],
        &key,
    )
    .await;
    let two = finished(client, &repo.id, &second.change_id).await;
    assert_eq!(two.outcome(), v1::LandingOutcome::Landed, "{two:#?}");
    let head2 = two.changes[0].landed_commit_id.clone();
    let c_two = two.changes[0]
        .tested_evaluation
        .as_ref()
        .unwrap()
        .rules
        .iter()
        .find(|rule| rule.name == "checks")
        .unwrap()
        .transferred
        .iter()
        .find(|pair| pair.target == "crates/c")
        .unwrap();
    assert_eq!(c_two.relation, "parent", "{c_two:#?}");
    assert_eq!(c_two.commit_id, head1, "{c_two:#?}");

    // A proposal off the new head finds `c`'s pass on the first landed
    // head, offered as `destination` by the landing service. The gate's
    // evaluation is the read `reef policy eval` cannot make: it names no
    // bookmark.
    let third = queue(
        client,
        &repo.id,
        &head2,
        &[(
            "crates/a/src/lib.rs",
            "pub fn parse(t: &str) -> u8 { t.len() as u8 + 10 }\n",
        )],
        &["crates/a"],
        &key,
    )
    .await;
    let gate = client
        .get_landing(v1::GetLandingRequest {
            repo: repo.id.clone(),
            change: third.change_id.clone(),
            ..v1::GetLandingRequest::default()
        })
        .await
        .unwrap()
        .landing
        .unwrap();
    let evaluation = gate.changes[0].evaluation.as_ref().unwrap();
    let c = rule(evaluation, "checks")
        .transferred
        .iter()
        .find(|pair| pair.target == "crates/c")
        .unwrap_or_else(|| panic!("c is not reused: {evaluation:#?}"));
    assert_eq!(c.relation, "destination", "{c:#?}");
    assert_eq!(c.commit_id, head1, "{c:#?}");
    assert_eq!(c.tree_id, head1_tree, "{c:#?}");

    // At an older operation, no tree is offered.
    let oldest = client
        .list_operations_limited(
            v1::ListOperationsRequest {
                repo: repo.id.clone(),
                ..v1::ListOperationsRequest::default()
            },
            100,
        )
        .await
        .unwrap()
        .items
        .last()
        .map(|operation| operation.id.clone())
        .expect("an operation");
    let then = evaluated(client, &repo.id, &third.commit_id).await;
    assert!(!then.cached.is_empty(), "{then:#?}");
    let older = client
        .evaluate_policy(v1::EvaluatePolicyRequest {
            repo: repo.id.clone(),
            revision: third.commit_id.clone(),
            at_operation: oldest,
            ..v1::EvaluatePolicyRequest::default()
        })
        .await
        .unwrap()
        .evaluation
        .unwrap();
    assert!(older.cached.is_empty(), "{older:#?}");
    executor.stop().await;
}

// 27.
#[tokio::test(flavor = "multi_thread")]
async fn a_wider_open_job_counts() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    daemon.handle.state().policy.set_select_wait(Duration::ZERO);
    let (main, _key, _passes) = setup(&daemon, &repo).await;
    let change = commit_on(
        client,
        &repo.id,
        &main.commit_id,
        &[(
            "crates/a/src/lib.rs",
            "pub fn parse(t: &str) -> u8 { t.len() as u8 + 11 }\n",
        )],
    )
    .await;
    // Hold the first pass: with a zero wait the pass can finish before the
    // timeout polls, and the first judgment would ask for `crates/a` only.
    let (_reached, release) = daemon
        .handle
        .state()
        .symbols
        .hold_next_pass(repo.id.parse().unwrap())
        .unwrap();
    propose(client, &repo.id, &change).await;
    let waiting = status_until(client, &repo.id, &change, AutomaticState::Waiting).await;
    assert_eq!(waiting.job_ids.len(), 1, "{waiting:#?}");
    let asked = asked_for(client, &repo.id, &waiting.job_ids).await;
    assert_eq!(asked[0].len(), 3, "{asked:?}");

    // The index catches up; a later judgment needs `crates/a` only, and
    // the wider open job is the job asked for.
    release.send(()).unwrap();
    let indexed = client
        .index_symbols(IndexSymbolsRequest {
            repo: repo.id.clone(),
            revision: change.commit_id.clone(),
            wait: Some(prost_types::Duration {
                seconds: 120,
                nanos: 0,
            }),
            ..IndexSymbolsRequest::default()
        })
        .await
        .unwrap();
    assert_eq!(
        indexed.status.unwrap().state(),
        v1::SymbolIndexState::Complete,
        "the index caught up"
    );
    daemon
        .handle
        .state()
        .policy
        .set_select_wait(Duration::from_secs(30));
    // The index pass ending changes no evaluation key, so mark the
    // proposal as the daemon does when something outside the keys changed,
    // and wait for the judgment that follows.
    let state = daemon.handle.state();
    state
        .automatic
        .mark(repo.id.parse().unwrap(), [change.change_id.clone()]);
    let judged = rejudged(client, &repo.id, &change, &waiting).await;
    assert_eq!(
        judged.state(),
        AutomaticState::Waiting,
        "the later judgment still waits: {judged:#?}"
    );
    let needed: Vec<&str> = judged
        .missing
        .iter()
        .map(|need| need.target.as_str())
        .collect();
    assert_eq!(
        needed,
        ["crates/a"],
        "the later judgment saw the index: {judged:#?}"
    );
    assert_eq!(
        judged.job_ids, waiting.job_ids,
        "the wider job still covers the narrower need: {judged:#?}"
    );
    let found = jobs(client, &repo.id).await;
    assert_eq!(found.len(), 1, "one job covers the wider need: {found:#?}");
    assert_eq!(found[0].spec.as_ref().unwrap().targets.len(), 3);
}

// 28.
#[tokio::test(flavor = "multi_thread")]
async fn the_selection_is_cached() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let (main, _key, _passes) = setup(&daemon, &repo).await;
    let change = commit_on(
        client,
        &repo.id,
        &main.commit_id,
        &[(
            "crates/a/src/lib.rs",
            "pub fn parse(t: &str) -> u8 { t.len() as u8 + 12 }\npub fn other() -> u8 { 0 }\n",
        )],
    )
    .await;
    propose(client, &repo.id, &change).await;
    status_until(client, &repo.id, &change, AutomaticState::Waiting).await;
    let first = daemon.handle.state().policy.selections_computed();
    assert!(first >= 1, "the proposal's parent's facts were computed");
    let _ = evaluated(client, &repo.id, &change.commit_id).await;
    let second = daemon.handle.state().policy.selections_computed();
    let _ = evaluated(client, &repo.id, &change.commit_id).await;
    let third = daemon.handle.state().policy.selections_computed();
    assert_eq!(
        third, second,
        "a judgment after a write-free computation reads the cache"
    );

    // Any store write is a new generation: the facts start from before it.
    let other = commit_on(
        client,
        &repo.id,
        &main.commit_id,
        &[("crates/b/src/lib.rs", "pub fn helper_b() -> u8 { 12 }\n")],
    )
    .await;
    client
        .index_symbols(IndexSymbolsRequest {
            repo: repo.id.clone(),
            revision: other.commit_id.clone(),
            wait: Some(prost_types::Duration {
                seconds: 120,
                nanos: 0,
            }),
            ..IndexSymbolsRequest::default()
        })
        .await
        .unwrap();
    let _ = evaluated(client, &repo.id, &change.commit_id).await;
    assert!(
        daemon.handle.state().policy.selections_computed() > third,
        "a store write recomputes"
    );
}

// 29.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_offers_both_parents() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let (main, _key, _passes) = setup(&daemon, &repo).await;
    let left = commit_on(
        client,
        &repo.id,
        &main.commit_id,
        &[(
            "crates/a/src/lib.rs",
            "pub fn parse(t: &str) -> u8 { t.len() as u8 + 13 }\n",
        )],
    )
    .await;
    let right = commit_on(
        client,
        &repo.id,
        &main.commit_id,
        &[("crates/b/src/lib.rs", "pub fn helper_b() -> u8 { 13 }\n")],
    )
    .await;
    let root = repo.root.clone();
    let parents = [left.commit_id.clone(), right.commit_id.clone()];
    let merge = tokio::task::spawn_blocking(move || merge_commit(&root, &parents))
        .await
        .unwrap();
    let evaluation = evaluated(client, &repo.id, &merge).await;
    let parents: Vec<&str> = evaluation
        .cached
        .iter()
        .filter(|tree| tree.relation == "parent")
        .map(|tree| tree.commit_id.as_str())
        .collect();
    assert_eq!(parents.len(), 2, "{evaluation:#?}");
    for commit in [&left.commit_id, &right.commit_id] {
        assert!(parents.contains(&commit.as_str()), "{evaluation:#?}");
    }
}

/// Indexes `revision`, waiting for the pass.
async fn index(client: &Client, repo: &str, revision: &str) {
    client
        .index_symbols(IndexSymbolsRequest {
            repo: repo.to_owned(),
            revision: revision.to_owned(),
            wait: Some(prost_types::Duration {
                seconds: 120,
                nanos: 0,
            }),
            ..IndexSymbolsRequest::default()
        })
        .await
        .unwrap();
}

// #511: a name's references in file versions the judged tree does not hold
// neither cap the lookup nor add a caller, and the tree's own versions
// decide, whichever version of a path the index stored last.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_judged_trees_references_count() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let (main, _key, _passes) = setup(&daemon, &repo).await;
    // A fourth crate whose one file calls `helper_b`.
    let base = commit_on(
        client,
        &repo.id,
        &main.commit_id,
        &[
            ("crates/d/Cargo.toml", "[package]\nname = \"d\"\n"),
            (
                "crates/d/src/lib.rs",
                "pub fn d() -> u8 { b::helper_b() }\n",
            ),
        ],
    )
    .await;
    index(client, &repo.id, &base.commit_id).await;
    // Indexed after `base`, so each of these versions is stored later than
    // `base`'s: `crates/c` no longer calls `helper_b`, `crates/a` now does,
    // `crates/d` calls it twice, and four more files in `crates/a` call it
    // 10,004 times in all, more than a lookup reads.
    let calls = format!(
        "pub fn m() {{\n{}}}\n",
        "    b::helper_b();\n".repeat(2_501)
    );
    let other = commit_on(
        client,
        &repo.id,
        &base.commit_id,
        &[
            ("crates/c/src/lib.rs", "pub fn c() -> u8 { 7 }\n"),
            (
                "crates/a/src/lib.rs",
                "pub fn parse(text: &str) -> u8 { text.len() as u8 }\n\
                 pub fn other() -> u8 { b::helper_b() }\n",
            ),
            (
                "crates/d/src/lib.rs",
                "pub fn d() -> u8 { b::helper_b() + b::helper_b() }\n",
            ),
            ("crates/a/src/m1.rs", &calls),
            ("crates/a/src/m2.rs", &calls),
            ("crates/a/src/m3.rs", &calls),
            ("crates/a/src/m4.rs", &calls),
        ],
    )
    .await;
    index(client, &repo.id, &other.commit_id).await;

    // The judged tree holds `base`'s versions: `crates/c`'s calls
    // `helper_b` and its newer one does not, `crates/a`'s does not and its
    // newer one does, and `crates/d`'s calls it, as its newer one does.
    let change = commit_on(
        client,
        &repo.id,
        &base.commit_id,
        &[("crates/b/src/lib.rs", "pub fn helper_b() -> u8 { 14 }\n")],
    )
    .await;
    let evaluation = evaluated(client, &repo.id, &change.commit_id).await;
    let parent = selection(&evaluation, "parent", "test");
    assert_eq!(parent.full, "", "{parent:#?}");
    let affected: Vec<(&str, &str, &str)> = parent
        .affected
        .iter()
        .map(|target| {
            (
                target.target.as_str(),
                target.why.as_str(),
                target.via.as_str(),
            )
        })
        .collect();
    assert_eq!(
        affected,
        vec![
            ("crates/b", "path", "crates/b/src/lib.rs"),
            ("crates/c", "calls", "helper_b"),
            ("crates/d", "calls", "helper_b"),
        ],
        "{parent:#?}"
    );
}

// #598.
#[tokio::test(flavor = "multi_thread")]
async fn an_upload_during_the_lookup_drops_no_caller() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let (main, _key, _passes) = setup(&daemon, &repo).await;
    let change = commit_on(
        client,
        &repo.id,
        &main.commit_id,
        &[("crates/b/src/lib.rs", "pub fn helper_b() -> u8 { 15 }\n")],
    )
    .await;
    index(client, &repo.id, &change.commit_id).await;
    let callers = |evaluation: &v1::PolicyEvaluation| {
        let parent = selection(evaluation, "parent", "test");
        assert_eq!(parent.full, "", "{parent:#?}");
        parent
            .affected
            .iter()
            .map(|target| {
                (
                    target.target.clone(),
                    target.why.clone(),
                    target.via.clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    let expected = vec![
        (
            "crates/b".to_owned(),
            "path".to_owned(),
            "crates/b/src/lib.rs".to_owned(),
        ),
        (
            "crates/c".to_owned(),
            "calls".to_owned(),
            "helper_b".to_owned(),
        ),
    ];

    let (held, release) = daemon
        .handle
        .state()
        .symbols
        .hold_next_selection_lookup(repo.id.parse().unwrap())
        .unwrap();
    let upload = async {
        tokio::task::spawn_blocking(move || held.recv_timeout(Duration::from_secs(120)))
            .await
            .unwrap()
            .expect("the selection lookup reached the hold");
        upload_caller(client, &repo.id, &change.commit_id).await;
        release.send(()).unwrap();
    };
    let ((), raced) = tokio::join!(upload, evaluated(client, &repo.id, &change.commit_id));
    assert_eq!(callers(&raced), expected, "the judgment the upload raced");

    let recomputed = evaluated(client, &repo.id, &change.commit_id).await;
    assert_eq!(
        callers(&recomputed),
        expected,
        "the judgment after the upload"
    );
}

/// Uploads a SCIP document for `crates/c/src/lib.rs` at `revision`: `c`'s
/// definition and its call of `helper_b`.
async fn upload_caller(client: &Client, repo: &str, revision: &str) {
    let text = FILES
        .iter()
        .find(|(path, _)| *path == "crates/c/src/lib.rs")
        .unwrap()
        .1;
    let occurrence =
        |symbol: &str, roles: scip::SymbolRole, start: i32, end: i32| scip::Occurrence {
            symbol: symbol.to_owned(),
            symbol_roles: roles as i32,
            typed_range: Some(scip::occurrence::TypedRange::SingleLineRange(
                scip::SingleLineRange {
                    line: 0,
                    start_character: start,
                    end_character: end,
                },
            )),
            ..scip::Occurrence::default()
        };
    let document = scip::Document {
        relative_path: "crates/c/src/lib.rs".to_owned(),
        position_encoding: scip::PositionEncoding::Utf8CodeUnitOffsetFromLineStart as i32,
        occurrences: vec![
            occurrence(
                "rust-analyzer cargo c 0.1.0 c().",
                scip::SymbolRole::Definition,
                7,
                8,
            ),
            occurrence(
                "rust-analyzer cargo b 0.1.0 helper_b().",
                scip::SymbolRole::UnspecifiedSymbolRole,
                22,
                30,
            ),
        ],
        ..scip::Document::default()
    };
    let uploaded = client
        .upload_scip_documents(UploadScipDocumentsRequest {
            repo: repo.to_owned(),
            revision: revision.to_owned(),
            tool: Some(ScipTool {
                name: "rust-analyzer".to_owned(),
                version: "0.0.1".to_owned(),
            }),
            documents: vec![ScipDocument {
                path: "crates/c/src/lib.rs".to_owned(),
                content_digest: reef_symbols::content_digest(text.as_bytes()),
                document: document.encode_to_vec(),
            }],
            ..UploadScipDocumentsRequest::default()
        })
        .await
        .unwrap();
    assert_eq!(uploaded.accepted, 1, "{uploaded:#?}");
}
