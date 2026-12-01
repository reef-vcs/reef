//! R3.20's compute budgets end to end: a spent cap asks for no new job and
//! does not queue, a person's raise lifts it for one tree, an agent's or the
//! repository's cap holds only what it covers and reopens with the window,
//! and a batch trial's time is shared among its members.
//!
//! The in-test executor claims `test` jobs with alice's executor key and
//! applies a fixed `hold` on the queue's clock between its claim and its
//! completion, so each job's `elapsed_ms` is that hold. It signs `fail` for
//! a tree with `bad.txt` and `pass` otherwise.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reef_api::v1::{
    self, AddEvidenceRequest, AutomaticState, ClaimJobRequest, CompleteJobRequest,
    CreateIdentityRequest, EditFilesRequest, EvaluatePolicyRequest, ExecutorInfo, FileDelete,
    FileEdit, GetInboxRequest, GetLandingRequest, IdentityKind as Kind, InboxBucket, InboxReason,
    JobOutcome, LandChangeRequest, LandingOutcome as Outcome, LandingReason as Reason,
    ListJobsRequest, ListProposalsRequest, ReadFileRequest, SignedEvidence,
    TransitionChangeRequest, edit_files_request, file_edit,
};
use reef_daemon::client::Client;
use reef_daemon::daemon::AppState;
use reef_daemon::testing::{SyntheticRepo, TestDaemon, no_automatic_snapshots};
use reef_evidence::session::Actor;
use reef_evidence::{Claim, Outcome as Verdict, SigningKey, TreeDigest};
use reef_testing::synth::Preset;
use serde_json::Map;
use tokio::sync::Notify;

/// `main`'s policy: `test` from alice's executor keys, with `[landing]`
/// lines and a `[budgets]` table.
fn policy(landing: &str, budgets: &str) -> String {
    let budgets = if budgets.is_empty() {
        String::new()
    } else {
        format!("[budgets]\n{budgets}\n")
    };
    format!(
        r#"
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

[landing]
{landing}

{budgets}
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

/// Deletes `path` from `change`, keeping its change id: an amendment.
async fn amend(client: &Client, repo: &str, change: &v1::Change, path: &str) -> v1::Change {
    client
        .edit_files(EditFilesRequest {
            repo: repo.to_owned(),
            target: Some(edit_files_request::Target::Revision(
                change.commit_id.clone(),
            )),
            edits: vec![
                FileEdit {
                    path: path.to_owned(),
                    action: Some(file_edit::Action::Delete(FileDelete {})),
                    executable: None,
                },
                FileEdit {
                    path: "fixed.txt".to_owned(),
                    action: Some(file_edit::Action::Content(b"fixed\n".to_vec())),
                    executable: None,
                },
            ],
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

/// Alice's human key: what a raise needs.
async fn person_key(client: &Client) -> SigningKey {
    client
        .issue_session_key("alice", Actor::Human, None, "")
        .await
        .unwrap()
        .signing_key
}

/// `main` with `policy` on a base commit; alice exists.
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

/// Proposes `change` (and its stack) for `main`.
async fn propose(client: &Client, repo: &str, change: &v1::Change) {
    propose_as(client, repo, change, v1::TransitionActor::Unspecified).await;
}

/// [`propose`], declaring `actor`.
async fn propose_as(client: &Client, repo: &str, change: &v1::Change, actor: v1::TransitionActor) {
    client
        .transition_change(TransitionChangeRequest {
            repo: repo.to_owned(),
            revision: change.commit_id.clone(),
            to: v1::LifecycleState::Proposed.into(),
            actor: actor.into(),
            stack: true,
            ..TransitionChangeRequest::default()
        })
        .await
        .unwrap();
}

/// Adds a person's `budget` pass on `change`'s tree, signed by `key`.
async fn raise(client: &Client, repo: &str, change: &v1::Change, key: &SigningKey) {
    let signed = signed("budget", Verdict::Pass, None, &change.tree_id, key);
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

/// `change`'s automatic status, if the daemon reports one.
async fn status(client: &Client, repo: &str, change: &v1::Change) -> Option<v1::AutomaticStatus> {
    client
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
        .and_then(|entry| entry.automatic)
}

/// Waits until `change`'s status is `state`, and returns it.
async fn status_until(
    client: &Client,
    repo: &str,
    change: &v1::Change,
    state: AutomaticState,
) -> v1::AutomaticStatus {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let found = status(client, repo, change).await;
        if let Some(found) = &found
            && found.state() == state
        {
            return found.clone();
        }
        assert!(
            Instant::now() < deadline,
            "{} never became {state:?}: {found:#?}",
            change.change_id
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Waits until the change leaves `Waiting`, so its job has ended: whatever
/// came of it.
async fn settled(client: &Client, repo: &str, change: &v1::Change) -> v1::AutomaticStatus {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let found = status(client, repo, change).await;
        if found
            .as_ref()
            .is_some_and(|found| found.state() != AutomaticState::Waiting)
        {
            return found.unwrap();
        }
        assert!(Instant::now() < deadline, "the job never ended: {found:#?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The change's latest landing, once it is no longer queued.
async fn finished(client: &Client, repo: &str, change: &str) -> v1::Landing {
    let deadline = Instant::now() + Duration::from_secs(120);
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

/// The `budget` object of `change`'s input from `EvaluatePolicy`.
async fn budget_input(client: &Client, repo: &str, change: &v1::Change) -> serde_json::Value {
    let response = client
        .evaluate_policy(EvaluatePolicyRequest {
            repo: repo.to_owned(),
            revision: change.commit_id.clone(),
            include_input: true,
            ..EvaluatePolicyRequest::default()
        })
        .await
        .unwrap();
    let json: serde_json::Value =
        serde_json::from_str(&response.evaluation.unwrap().input_json).unwrap();
    json["budget"].clone()
}

/// The in-test executor: claims `test` jobs, holds each for `hold` on the
/// queue's clock, and signs `fail` for a tree with `bad.txt`.
struct Executor {
    stop: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}

impl Executor {
    fn start(
        client: &Client,
        repo: &str,
        key: SigningKey,
        state: Arc<AppState>,
        hold: Duration,
        gate: Option<Arc<Notify>>,
    ) -> Executor {
        let stop = Arc::new(AtomicBool::new(false));
        let client = client.clone();
        let repo = repo.to_owned();
        let stopping = Arc::clone(&stop);
        let task = tokio::spawn(async move {
            while !stopping.load(Ordering::SeqCst) {
                let Ok(response) = client
                    .claim_job(ClaimJobRequest {
                        executor: Some(ExecutorInfo {
                            name: "test-executor".to_owned(),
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
                        lease: Some(prost_types::Duration {
                            seconds: 600,
                            nanos: 0,
                        }),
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
                state.executor.advance(hold);
                if let Some(gate) = &gate {
                    gate.notified().await;
                }
                let bad = client
                    .read_file(ReadFileRequest {
                        repo: repo.clone(),
                        revision: spec.commit_id.clone(),
                        path: "bad.txt".to_owned(),
                        skip_snapshot: true,
                        ..ReadFileRequest::default()
                    })
                    .await
                    .is_ok();
                let verdict = if bad { Verdict::Fail } else { Verdict::Pass };
                let targets: Vec<Option<&str>> = if spec.targets.is_empty() {
                    vec![None]
                } else {
                    spec.targets.iter().map(|t| Some(t.as_str())).collect()
                };
                let evidence = targets
                    .into_iter()
                    .map(|target| signed("test", verdict, target, &spec.tree_id, &key))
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
        Executor { stop, task }
    }

    async fn stop(self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.task.await;
    }
}

const LANDING: &str = "checks = \"batch\"\nautomatic = false\nbatch_max = 2\nbatch_wait = \"5s\"";

/// A and its first job held 6 minutes and failed; A amended back to a tree
/// that passes, and proposed again, so its proposal cap is spent. Returns A
/// as amended.
async fn spent_proposal(
    daemon: &TestDaemon,
    repo: &SyntheticRepo,
    main: &v1::Change,
) -> v1::Change {
    let client = &daemon.client;
    let change = commit_on(client, &repo.id, &main.commit_id, &[("bad.txt", "bad\n")]).await;
    propose(client, &repo.id, &change).await;
    status_until(client, &repo.id, &change, AutomaticState::Waiting).await;
    // The job ended: failed, and its time spent the proposal's cap.
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let found = status(client, &repo.id, &change).await;
        if found.as_ref().is_some_and(|found| {
            matches!(
                found.state(),
                AutomaticState::Needs | AutomaticState::Budget
            )
        }) {
            break;
        }
        assert!(Instant::now() < deadline, "the job never ended: {found:#?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let amended = amend(client, &repo.id, &change, "bad.txt").await;
    propose(client, &repo.id, &amended).await;
    amended
}

// 15. A spent proposal cap asks for nothing more and does not enter the
// queue; the inbox puts it in needs-you-now. The inbox reason arrives with
// the inbox's own change.
#[ignore = "the inbox reason is added in R3.20's inbox change"]
#[tokio::test(flavor = "multi_thread")]
async fn a_spent_proposal_asks_for_nothing_more() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(&daemon, &repo, &policy(LANDING, "proposal = \"5m\"")).await;
    let executor = Executor::start(
        client,
        &repo.id,
        trusted_key(client).await,
        Arc::clone(daemon.handle.state()),
        Duration::from_mins(6),
        None,
    );
    let change = spent_proposal(&daemon, &repo, &main).await;
    let held = status_until(client, &repo.id, &change, AutomaticState::Budget).await;
    assert_eq!(held.missing[0].kind, "budget", "{held:#?}");
    assert_eq!(held.missing[0].target, "proposal", "{held:#?}");
    assert_eq!(
        &held.next[..9],
        [
            "reef", "evidence", "add", "--kind", "budget", "--result", "pass", "--actor", "human"
        ]
    );
    assert_eq!(held.next[9], "-r");
    assert_eq!(jobs(client, &repo.id).await.len(), 1);

    let inbox = client.get_inbox(GetInboxRequest::default()).await.unwrap();
    let section = &inbox.sections[0];
    let item = section
        .needs_you_now
        .iter()
        .find(|item| item.change_id == change.change_id)
        .unwrap_or_else(|| panic!("not needs-you-now: {section:#?}"));
    assert_eq!(item.reason(), InboxReason::Budget);
    assert_eq!(item.bucket(), InboxBucket::NeedsYouNow);

    let response = client
        .land_change(LandChangeRequest {
            repo: repo.id.clone(),
            revision: change.commit_id.clone(),
            wait_ms: 0,
            ..LandChangeRequest::default()
        })
        .await
        .unwrap();
    let landing = response.landing.expect("a blocked landing");
    assert_eq!(landing.outcome(), Outcome::Blocked, "{landing:#?}");
    assert_eq!(landing.reason(), Reason::Policy, "{landing:#?}");
    assert!(
        landing.message.contains("compute budget is spent"),
        "{landing:#?}"
    );
    executor.stop().await;
}

// 16. A person's raise on the tree runs it; the rule is satisfied and the
// job it lacked is asked for.
#[tokio::test(flavor = "multi_thread")]
async fn a_persons_raise_runs_the_tree() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(&daemon, &repo, &policy(LANDING, "proposal = \"5m\"")).await;
    let executor = Executor::start(
        client,
        &repo.id,
        trusted_key(client).await,
        Arc::clone(daemon.handle.state()),
        Duration::from_mins(6),
        None,
    );
    let change = spent_proposal(&daemon, &repo, &main).await;
    status_until(client, &repo.id, &change, AutomaticState::Budget).await;
    let person = person_key(client).await;
    raise(client, &repo.id, &change, &person).await;
    let waiting = status_until(client, &repo.id, &change, AutomaticState::Waiting).await;
    assert!(
        waiting.missing.iter().all(|need| need.kind != "budget"),
        "{waiting:#?}"
    );
    assert_eq!(jobs(client, &repo.id).await.len(), 2);
    status_until(client, &repo.id, &change, AutomaticState::Ready).await;
    executor.stop().await;
}

// 17. An agent's cap holds only its own proposals; a person's has none,
// and another agent asks for its job.
#[ignore = "the inbox reason is added in R3.20's inbox change"]
#[tokio::test(flavor = "multi_thread")]
async fn an_agents_cap_holds_only_its_proposals() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(&daemon, &repo, &policy(LANDING, "agent = \"5m\"")).await;
    let executor = Executor::start(
        client,
        &repo.id,
        trusted_key(client).await,
        Arc::clone(daemon.handle.state()),
        Duration::from_mins(6),
        None,
    );
    let alpha = client.clone().with_agent("alpha").unwrap();
    let first = commit_on(&alpha, &repo.id, &main.commit_id, &[("a1.txt", "a\n")]).await;
    propose(&alpha, &repo.id, &first).await;
    status_until(client, &repo.id, &first, AutomaticState::Waiting).await;
    status_until(client, &repo.id, &first, AutomaticState::Ready).await;

    let second = commit_on(&alpha, &repo.id, &main.commit_id, &[("a2.txt", "a\n")]).await;
    propose(&alpha, &repo.id, &second).await;
    let held = status_until(client, &repo.id, &second, AutomaticState::Budget).await;
    assert_eq!(held.missing[0].target, "agent", "{held:#?}");

    let inbox = client.get_inbox(GetInboxRequest::default()).await.unwrap();
    let item = inbox.sections[0]
        .watching
        .iter()
        .find(|item| item.change_id == second.change_id)
        .unwrap_or_else(|| panic!("not watching: {:#?}", inbox.sections[0]));
    assert_eq!(item.reason(), InboxReason::InReview);
    assert!(item.headline.starts_with("Held:"), "{item:#?}");

    let beta = client.clone().with_agent("beta").unwrap();
    let theirs = commit_on(&beta, &repo.id, &main.commit_id, &[("b1.txt", "b\n")]).await;
    propose(&beta, &repo.id, &theirs).await;
    status_until(client, &repo.id, &theirs, AutomaticState::Waiting).await;

    let theirs = commit_on(client, &repo.id, &main.commit_id, &[("p1.txt", "p\n")]).await;
    propose_as(client, &repo.id, &theirs, v1::TransitionActor::Human).await;
    status_until(client, &repo.id, &theirs, AutomaticState::Waiting).await;
    executor.stop().await;
}

// 18. The repository's cap holds every proposal until its window moves,
// then the held one asks for its job with nothing changed on it.
#[tokio::test(flavor = "multi_thread")]
async fn the_repository_cap_reopens() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(&daemon, &repo, &policy(LANDING, "repository = \"10m\"")).await;
    let executor = Executor::start(
        client,
        &repo.id,
        trusted_key(client).await,
        Arc::clone(daemon.handle.state()),
        Duration::from_mins(6),
        None,
    );
    let alpha = client.clone().with_agent("alpha").unwrap();
    let beta = client.clone().with_agent("beta").unwrap();
    for (agent, name) in [(&alpha, "a.txt"), (&beta, "b.txt")] {
        let change = commit_on(agent, &repo.id, &main.commit_id, &[(name, "x\n")]).await;
        propose(agent, &repo.id, &change).await;
        status_until(client, &repo.id, &change, AutomaticState::Waiting).await;
        settled(client, &repo.id, &change).await;
    }
    let third = commit_on(&alpha, &repo.id, &main.commit_id, &[("c.txt", "x\n")]).await;
    propose(&alpha, &repo.id, &third).await;
    let held = status_until(client, &repo.id, &third, AutomaticState::Budget).await;
    assert_eq!(held.missing[0].target, "repository", "{held:#?}");
    assert_eq!(jobs(client, &repo.id).await.len(), 2);

    let state = Arc::clone(daemon.handle.state());
    state.executor.advance(Duration::from_hours(25));
    state.executor.tick();
    let probe = budget_input(client, &repo.id, &third).await;
    assert_eq!(probe["repository_ms"], 0, "{probe}");
    state.automatic.mark_all(state.repos.ids()[0]);
    status_until(client, &repo.id, &third, AutomaticState::Ready).await;
    assert_eq!(jobs(client, &repo.id).await.len(), 3);
    executor.stop().await;
}

// 19. A batch trial's time is shared among the members it tested.
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_job_is_shared_among_its_members() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(&daemon, &repo, &policy(LANDING, "proposal = \"100h\"")).await;
    let short = Executor::start(
        client,
        &repo.id,
        trusted_key(client).await,
        Arc::clone(daemon.handle.state()),
        Duration::from_mins(2),
        None,
    );
    let alpha = client.clone().with_agent("alpha").unwrap();
    let beta = client.clone().with_agent("beta").unwrap();
    let a = commit_on(&alpha, &repo.id, &main.commit_id, &[("a.txt", "a\n")]).await;
    let b = commit_on(&beta, &repo.id, &main.commit_id, &[("b.txt", "b\n")]).await;
    for (agent, change) in [(&alpha, &a), (&beta, &b)] {
        propose(agent, &repo.id, change).await;
        status_until(client, &repo.id, change, AutomaticState::Waiting).await;
        status_until(client, &repo.id, change, AutomaticState::Ready).await;
    }
    short.stop().await;
    for change in [&a, &b] {
        let response = client
            .land_change(LandChangeRequest {
                repo: repo.id.clone(),
                revision: change.commit_id.clone(),
                wait_ms: 0,
                actor: v1::TransitionActor::Agent.into(),
                ..LandChangeRequest::default()
            })
            .await
            .unwrap();
        let landing = response.landing.expect("a queued landing");
        assert_eq!(landing.outcome(), Outcome::Queued, "{landing:#?}");
    }
    let gate = Arc::new(Notify::new());
    let long = Executor::start(
        client,
        &repo.id,
        trusted_key(client).await,
        Arc::clone(daemon.handle.state()),
        Duration::from_mins(4),
        Some(Arc::clone(&gate)),
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    while jobs(client, &repo.id).await.len() < 3 {
        assert!(
            Instant::now() < deadline,
            "the trial job was never asked for"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for change in [&a, &b] {
        let budget = budget_input(client, &repo.id, change).await;
        let proposal = budget["proposal_ms"].as_i64().unwrap();
        let repository = budget["repository_ms"].as_i64().unwrap();
        assert!(
            (4 * 60_000..4 * 60_000 + 5_000).contains(&proposal),
            "{budget}"
        );
        assert!(
            (8 * 60_000..8 * 60_000 + 10_000).contains(&repository),
            "{budget}"
        );
    }
    gate.notify_one();
    let landed = finished(client, &repo.id, &a.change_id).await;
    assert_eq!(landed.outcome(), Outcome::Landed, "{landed:#?}");
    let tested = landed.changes[0].tested_evaluation.as_ref().unwrap();
    assert!(
        tested.rules.iter().all(|rule| {
            !(rule.name == reef_policy::BUDGET_RULE
                && rule.status() == v1::PolicyRuleStatus::Unsatisfied)
        }),
        "{tested:#?}"
    );
    long.stop().await;
}

// 20. Without a table, jobs are charged but nothing is ever held.
#[tokio::test(flavor = "multi_thread")]
async fn no_table_charges_but_never_holds() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(&daemon, &repo, &policy(LANDING, "")).await;
    let executor = Executor::start(
        client,
        &repo.id,
        trusted_key(client).await,
        Arc::clone(daemon.handle.state()),
        Duration::from_mins(6),
        None,
    );
    let change = commit_on(client, &repo.id, &main.commit_id, &[("a.txt", "a\n")]).await;
    propose(client, &repo.id, &change).await;
    status_until(client, &repo.id, &change, AutomaticState::Ready).await;
    let budget = budget_input(client, &repo.id, &change).await;
    assert_eq!(budget["measured"], true, "{budget}");
    assert!(
        budget["proposal_ms"].as_i64().unwrap() >= 6 * 60_000,
        "{budget}"
    );
    executor.stop().await;
}
