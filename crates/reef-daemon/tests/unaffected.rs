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

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reef_api::v1::{
    self, AddEvidenceRequest, AutomaticState, CreateIdentityRequest, EditFilesRequest, FileEdit,
    GetJobRequest, IdentityKind as Kind, SignedEvidence, TransitionChangeRequest,
    edit_files_request, file_edit,
};
use reef_daemon::client::Client;
use reef_daemon::testing::{SyntheticRepo, TestDaemon, no_automatic_snapshots};
use reef_evidence::session::Actor;
use reef_evidence::{Claim, Outcome as Verdict, SigningKey, TreeDigest};
use reef_testing::synth::Preset;
use serde_json::Map;

/// `main`'s policy: `test` per crate, from alice's executor keys, reusing an
/// unaffected target's pass from a related tree, landing automatically in
/// batches of two.
fn policy(extra: &str) -> String {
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
automatic = true
batch_max = 2
batch_wait = "1m"
"#
    )
}

/// The rule's `uses` table: every crate depends on nothing.
const NO_DEPS: &str = r#"
[transfer.uses]
"crates/*" = []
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

/// Adds a `pass` of `kind` on `tree` for `target`, and returns its id.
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

const FILES: [(&str, &str); 7] = [
    ("crates/a/Cargo.toml", "[package]\nname = \"a\"\n"),
    (
        "crates/a/src/lib.rs",
        "pub fn parse(text: &str) -> u8 { text.len() as u8 }\n",
    ),
    ("crates/b/Cargo.toml", "[package]\nname = \"b\"\n"),
    (
        "crates/b/src/lib.rs",
        "pub fn helper_b() -> u8 { 2 }\n",
    ),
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

/// `main` with the three crates and the policy; alice exists, and each
/// target of `main`'s tree has a passing `test` from her executor key.
async fn setup(daemon: &TestDaemon, repo: &SyntheticRepo) -> (v1::Change, SigningKey) {
    setup_with(daemon, repo, NO_DEPS).await
}

/// [`setup`] with `extra` after the rule (a `uses` table or a mode).
async fn setup_with(
    daemon: &TestDaemon,
    repo: &SyntheticRepo,
    extra: &str,
) -> (v1::Change, SigningKey) {
    let client = &daemon.client;
    client
        .create_identity(CreateIdentityRequest {
            name: "alice".to_owned(),
            kind: Kind::Person.into(),
            ..CreateIdentityRequest::default()
        })
        .await
        .unwrap();
    let text = policy(extra);
    let mut files = FILES.to_vec();
    files.push(("README.md", "base\n"));
    files.push(("reef-policy.toml", text.as_str()));
    let main = commit_on(client, &repo.id, "root()", &files).await;
    bookmark(repo, "main", &main.commit_id).await;
    let key = trusted_key(client).await;
    for target in ["crates/a", "crates/b", "crates/c"] {
        pass(client, &repo.id, &main.tree_id, "test", Some(target), &key).await;
    }
    (main, key)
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

/// The `test` targets the automatic service asked for, one list per job.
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

// 18. On `main` this passes as written: nothing is reused yet, so an
// automatic proposal asks for every target. PR 2 turns it into test 19.
#[tokio::test(flavor = "multi_thread")]
async fn a_proposal_today_asks_for_every_target() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let (main, _key) = setup(&daemon, &repo).await;
    let change = commit_on(
        client,
        &repo.id,
        &main.commit_id,
        &[("crates/a/src/lib.rs", "pub fn parse(_text: &str) -> u8 { 1 }\n")],
    )
    .await;
    propose(client, &repo.id, &change).await;
    let waiting = status_until(client, &repo.id, &change, AutomaticState::Waiting).await;
    let mut asked = asked_for(client, &repo.id, &waiting.job_ids).await;
    asked.sort();
    assert_eq!(
        asked,
        vec![vec![
            "crates/a".to_owned(),
            "crates/b".to_owned(),
            "crates/c".to_owned(),
        ]],
        "{waiting:#?}"
    );
}
