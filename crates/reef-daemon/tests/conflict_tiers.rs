//! Resolution tiers and attempt caps through the daemon (R3.28, ADR 0082):
//! a `reef-policy.toml` on `main` gives each conflict a tier and a cap; a
//! conflict that may not be attempted waits for a person, who allows it;
//! a resolution is listed on its proposal and, unless its tier is `land`,
//! lands only with a person's sign-off. Conflicts are made as R3.27's tests
//! make them: two workspaces write one file, and the second change is
//! rebased onto the first outside the daemon.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hyper_util::client::legacy::Client as HttpClient;
use hyper_util::rt::TokioExecutor;
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use reef_api::v1::conflict_service_client::ConflictServiceClient;
use reef_api::v1::{
    self, AddEvidenceRequest, AssignConflictRequest, ChangeStep, ClaimConflictRequest,
    ClaimInstructionRequest, CommentKind, ConflictAssignment, ConflictAssignmentReason as Reason,
    ConflictAssignmentState as State, ConflictTier, CreateCommentRequest, CreateIdentityRequest,
    CreateWorkspaceRequest, EditFilesRequest, EvaluatePolicyRequest, GetCommentRequest,
    GetConflictAssignmentRequest, GetConflictRequest, GetWorkspaceRequest, HelpInput, HelpReason,
    HelpState, IdentityKind as Kind, InstructionCause, LandChangeRequest,
    LandingOutcome as Outcome, LandingReason, ListCommentsRequest, ListConflictAssignmentsRequest,
    ListOperationsRequest, OperationFilter, OperationKind, PolicyDecision,
    PolicyRuleStatus as RuleStatus, ReleaseConflictRequest, SignedEvidence, TransitionActor,
    Workspace, edit_files_request, file_edit,
};
use reef_daemon::client::Client;
use reef_daemon::testing::{
    SyntheticRepo, TestDaemon, WebConnector, no_automatic_snapshots, test_settings, web_connector,
};
use reef_evidence::session::Actor;
use reef_evidence::webauthn::Algorithm;
use reef_evidence::webauthn::testing::Authenticator;
use reef_evidence::{Claim, Outcome as Verdict, TreeDigest};
use reef_testing::synth::Preset;
use serde_json::Map;
use tonic::body::Body;
use tonic::codegen::http::Uri;
use tonic::service::Interceptor;
use tonic::service::interceptor::InterceptedService;
use tonic::{Request, Status};
use tonic_web::{GrpcWebClientLayer, GrpcWebClientService};
use tower::Layer as _;

const OWNERS: &str = "version = 1\n[owners]\nidentities = [\"alice\"]\n";

#[path = "common/device.rs"]
mod device;

async fn fixture(conflicts: &str) -> (TestDaemon, SyntheticRepo) {
    fixture_with(conflicts, |_| {}).await
}

async fn fixture_with(
    conflicts: &str,
    configure: impl FnOnce(&mut reef_daemon::config::Config),
) -> (TestDaemon, SyntheticRepo) {
    let (daemon, repo) = TestDaemon::with_synthetic_repo_and(Preset::Small, |config| {
        no_automatic_snapshots(config);
        config.file.history.enabled = false;
        // R3.29 test 11 answers through the remote listener, and test 22
        // pairs a phone at its origin (R3.40).
        device::phone_daemon(config);
        configure(config);
    })
    .await;
    daemon.handle.state().manager.scheduler().pause_watcher();
    daemon
        .handle
        .state()
        .assignments
        .set_grace(Duration::from_hours(1));
    policy_on_main(&daemon.client, &repo, &format!("{OWNERS}{conflicts}")).await;
    daemon
        .client
        .create_identity(CreateIdentityRequest {
            name: "alice".to_owned(),
            kind: Kind::Person.into(),
            ..CreateIdentityRequest::default()
        })
        .await
        .unwrap();
    (daemon, repo)
}

/// `main` moved to a new commit on `main` (or the root) with `policy`.
async fn policy_on_main(client: &Client, repo: &SyntheticRepo, policy: &str) {
    let on = if bookmark_exists(client, &repo.id).await {
        "main"
    } else {
        "root()"
    };
    let main = client
        .edit_files(EditFilesRequest {
            repo: repo.id.clone(),
            target: Some(edit_files_request::Target::NewOn(on.to_owned())),
            edits: vec![v1::FileEdit {
                path: "reef-policy.toml".to_owned(),
                action: Some(file_edit::Action::Content(policy.as_bytes().to_vec())),
                executable: None,
            }],
            ..EditFilesRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap();
    bookmark(repo, "main", &main.commit_id).await;
}

async fn bookmark_exists(client: &Client, repo: &str) -> bool {
    client
        .get_change(v1::GetChangeRequest {
            repo: repo.to_owned(),
            revision: "main".to_owned(),
            skip_snapshot: true,
            ..v1::GetChangeRequest::default()
        })
        .await
        .is_ok()
}

/// The repository at `root`, loaded at its head with jj-lib.
fn load(root: &Path) -> std::sync::Arc<ReadonlyRepo> {
    use jj_lib::default_backend_factories::{
        default_backend_factories, default_working_copy_factories,
    };
    let settings = test_settings();
    let workspace = jj_lib::default_backend_factories::default_workspace_loader_factory()
        .create(root)
        .unwrap()
        .load(
            &settings,
            &default_backend_factories(),
            &default_working_copy_factories(),
        )
        .unwrap();
    pollster::block_on(workspace.repo_loader().load_at_head(None)).unwrap()
}

async fn bookmark(repo: &SyntheticRepo, name: &str, commit: &str) {
    let (root, name, commit) = (repo.root.clone(), name.to_owned(), commit.to_owned());
    tokio::task::spawn_blocking(move || {
        use jj_lib::op_store::RefTarget;
        use jj_lib::ref_name::RefName;
        let repo = load(&root);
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

/// `commit` rebased onto `onto` outside the daemon; the new commit's id.
fn rebase(root: &Path, commit: &str, onto: &str) -> String {
    let repo = load(root);
    let mut tx = repo.start_transaction();
    let store = tx.repo().store().clone();
    let old = pollster::block_on(store.get_commit_async(&CommitId::try_from_hex(commit).unwrap()))
        .unwrap();
    let new = pollster::block_on(jj_lib::rewrite::rebase_commit(
        tx.repo_mut(),
        old.clone(),
        vec![CommitId::try_from_hex(onto).unwrap()],
    ))
    .unwrap();
    tx.repo_mut()
        .set_rewritten_commit(old.id().clone(), new.id().clone());
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    pollster::block_on(tx.commit("rebase")).unwrap();
    new.id().hex()
}

async fn create(client: &Client, repo: &str, owner: &str, change: Option<&str>) -> Workspace {
    client
        .create_workspace(CreateWorkspaceRequest {
            repo: repo.to_owned(),
            owner: owner.to_owned(),
            start: change.map(|c| v1::create_workspace_request::Start::Change(c.to_owned())),
            ..CreateWorkspaceRequest::default()
        })
        .await
        .unwrap()
        .workspace
        .unwrap()
}

async fn write(client: &Client, ws: &Workspace, file: &str, text: &str) -> v1::Change {
    let path = Path::new(&ws.path).join(file);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
    let snapshot = client.snapshot_workspace("", &ws.id, "").await.unwrap();
    assert!(snapshot.changed);
    client
        .get_change(v1::GetChangeRequest {
            repo: ws.repo_id.clone(),
            revision: snapshot.commit_id,
            skip_snapshot: true,
            ..v1::GetChangeRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap()
}

struct Scene {
    b: Workspace,
    /// The conflicted commit.
    rebased: String,
}

/// Workspaces `a` and `b` write `file`; `b`'s change is rebased onto
/// `a`'s while `b` is live, so `b` owns the conflict.
async fn scene(daemon: &TestDaemon, repo: &SyntheticRepo, file: &str) -> Scene {
    let client = &daemon.client;
    let a = create(client, &repo.id, "agent-a@test", None).await;
    let b = create(client, &repo.id, "agent-b@test", None).await;
    let a_commit = write(client, &a, file, "one\nfrom a\nthree\n")
        .await
        .commit_id;
    let b_commit = write(client, &b, file, "one\nfrom b\nthree\n")
        .await
        .commit_id;
    let rebased = rebase(&repo.root, &b_commit, &a_commit);
    Scene { b, rebased }
}

async fn the_one(client: &Client, repo: &str) -> ConflictAssignment {
    let open = client
        .list_conflict_assignments(
            ListConflictAssignmentsRequest {
                repo: repo.to_owned(),
                ..ListConflictAssignmentsRequest::default()
            },
            0,
        )
        .await
        .unwrap()
        .items;
    assert_eq!(open.len(), 1, "{open:#?}");
    open.into_iter().next().unwrap()
}

async fn read_workspace(client: &Client, ws: &Workspace) -> Workspace {
    client
        .get_workspace(GetWorkspaceRequest {
            workspace: ws.id.clone(),
            ..GetWorkspaceRequest::default()
        })
        .await
        .unwrap()
        .workspace
        .unwrap()
}

async fn step(client: &Client, ws: &Workspace) -> ChangeStep {
    read_workspace(client, ws).await.step()
}

// The web page client, copied from `tests/web_review.rs:32-91` (R3.31),
// which two files use; moving it would put tonic-web's client into the
// daemon's `testing` module.
/// Adds `authorization: Bearer <token>`.
#[derive(Clone)]
struct Bearer(String);

impl Interceptor for Bearer {
    fn call(&mut self, mut request: Request<()>) -> Result<Request<()>, Status> {
        request.metadata_mut().insert(
            "authorization",
            format!("Bearer {}", self.0).parse().unwrap(),
        );
        Ok(request)
    }
}

type Web = InterceptedService<
    GrpcWebClientService<HttpClient<WebConnector, tonic_web::GrpcWebCall<Body>>>,
    Bearer,
>;

/// A page's connection: a web UI session's origin and token.
#[derive(Clone)]
struct Page {
    origin: Uri,
    token: String,
}

impl Page {
    async fn open(client: &Client) -> Page {
        let session = client.create_web_session(false, "").await.unwrap();
        let (_, token) = session.session_url.split_once("#session=").unwrap();
        Page {
            origin: session.url.parse().unwrap(),
            token: token.to_owned(),
        }
    }

    fn service(&self) -> Web {
        let client = HttpClient::builder(TokioExecutor::new()).build(web_connector());
        InterceptedService::new(
            GrpcWebClientLayer::new().layer(client),
            Bearer(self.token.clone()),
        )
    }

    /// The session as the daemon records it: the first 16 hex digits of
    /// its token's digest.
    fn session_id(&self) -> String {
        blake3::hash(self.token.as_bytes()).to_hex()[..16].to_owned()
    }

    fn conflicts(&self) -> ConflictServiceClient<Web> {
        ConflictServiceClient::with_origin(self.service(), self.origin.clone())
    }
}

fn reason(status: &Status) -> String {
    reef_daemon::error::detail_of(status)
        .map(|detail| detail.reason)
        .unwrap_or_default()
}

fn rule(status: &Status) -> String {
    reef_daemon::error::detail_of(status)
        .and_then(|detail| detail.metadata.get("rule").cloned())
        .unwrap_or_default()
}

/// The assignment's events, oldest first, every page.
async fn events_of(
    client: &Client,
    repo: &str,
    assignment: &str,
) -> Vec<v1::ConflictAssignmentEvent> {
    client
        .get_conflict_assignment(GetConflictAssignmentRequest {
            repo: repo.to_owned(),
            assignment: assignment.to_owned(),
            ..GetConflictAssignmentRequest::default()
        })
        .await
        .unwrap()
        .events
}

/// What a page's conflict calls carry.
fn web_assign(
    repo: &str,
    assignment: &str,
    expected: &str,
    target: v1::assign_conflict_request::Target,
) -> AssignConflictRequest {
    AssignConflictRequest {
        repo: repo.to_owned(),
        assignment: assignment.to_owned(),
        expected_conflict_id: expected.to_owned(),
        target: Some(target),
        ..AssignConflictRequest::default()
    }
}

/// A commit on `parent` writing `files`, outside the daemon, as the jj CLI
/// would; its id.
fn commit_outside(root: &Path, parent: &str, files: &[(&str, &str)]) -> String {
    use jj_lib::backend::{CopyId, TreeValue};
    use jj_lib::repo_path::RepoPathBuf;
    let repo = load(root);
    let mut tx = repo.start_transaction();
    let store = tx.repo().store().clone();
    let parent =
        pollster::block_on(store.get_commit_async(&CommitId::try_from_hex(parent).unwrap()))
            .unwrap();
    let mut builder = jj_lib::merged_tree_builder::MergedTreeBuilder::new(parent.tree());
    for (file, text) in files {
        let path = RepoPathBuf::from_internal_string(*file).unwrap();
        let id = pollster::block_on(store.write_file(&path, &mut text.as_bytes())).unwrap();
        builder.set_or_remove(
            path,
            Some(TreeValue::File {
                id,
                executable: false,
                copy_id: CopyId::placeholder(),
            }),
        );
    }
    let tree = pollster::block_on(builder.write_tree()).unwrap();
    let commit = pollster::block_on(
        tx.repo_mut()
            .new_commit(vec![parent.id().clone()], tree)
            .set_description("outside")
            .write(),
    )
    .unwrap();
    pollster::block_on(tx.commit("outside")).unwrap();
    commit.id().hex()
}

fn assign(repo: &str, assignment: &str, actor: TransitionActor) -> AssignConflictRequest {
    AssignConflictRequest {
        repo: repo.to_owned(),
        assignment: assignment.to_owned(),
        target: Some(v1::assign_conflict_request::Target::Allow(true)),
        actor: actor.into(),
        ..AssignConflictRequest::default()
    }
}

/// `builtin:resolution`'s status for `revision`.
async fn resolution_rule(client: &Client, repo: &str, revision: &str) -> RuleStatus {
    let evaluation = client
        .evaluate_policy(EvaluatePolicyRequest {
            repo: repo.to_owned(),
            revision: revision.to_owned(),
            ..EvaluatePolicyRequest::default()
        })
        .await
        .unwrap()
        .evaluation
        .unwrap();
    evaluation
        .rules
        .iter()
        .find(|rule| rule.name == "builtin:resolution")
        .unwrap_or_else(|| panic!("no builtin:resolution in {evaluation:#?}"))
        .status()
}

/// A person's (`who`'s, actor `actor`) sign-off on `tree`.
async fn sign_off(client: &Client, repo: &str, who: &str, actor: Actor, at: &v1::Change) {
    let key = client
        .issue_session_key(who, actor, None, "")
        .await
        .unwrap()
        .signing_key;
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let started = UNIX_EPOCH + Duration::from_secs(secs);
    let claim = Claim {
        kind: "signoff".to_owned(),
        result: Verdict::Pass,
        target: None,
        started_on: started,
        finished_on: started + Duration::from_secs(1),
        artifacts: Vec::new(),
        annotations: Map::new(),
    };
    let evidence = SignedEvidence {
        envelope: claim
            .sign(&TreeDigest::git(&at.tree_id).unwrap(), &key)
            .unwrap()
            .to_bytes(),
        public_key: key.public_key().spki().to_vec(),
    };
    client
        .add_evidence(AddEvidenceRequest {
            repo: repo.to_owned(),
            envelope: evidence.envelope,
            public_key: evidence.public_key,
            revision: at.commit_id.clone(),
            ..AddEvidenceRequest::default()
        })
        .await
        .unwrap();
}

// Test 4: an `ask` conflict waits for a person; an agent can neither claim
// nor allow it; a person's go-ahead hands it to its owner as attempt 1.
#[tokio::test(flavor = "multi_thread")]
async fn ask_blocks_until_a_person_allows() {
    let (daemon, repo) = fixture("[conflicts]\ntier = \"ask\"\n").await;
    let client = &daemon.client;
    let s = scene(&daemon, &repo, "conflict.txt").await;
    let blocked = the_one(client, &repo.id).await;
    assert_eq!(
        (blocked.state(), blocked.reason()),
        (State::Blocked, Reason::Ask)
    );
    assert_eq!(blocked.tier.as_ref().unwrap().tier(), ConflictTier::Ask);
    assert_eq!((blocked.attempts, blocked.attempt_limit), (0, 3));
    assert_eq!(
        blocked.owner.as_ref().unwrap().workspace_id,
        s.b.id,
        "kept for the go-ahead"
    );
    assert_eq!(step(client, &s.b).await, ChangeStep::Ask);

    let resolver = create(client, &repo.id, "resolver@test", None).await;
    let refused = client
        .claim_conflict(ClaimConflictRequest {
            repo: repo.id.clone(),
            workspace: resolver.id.clone(),
            assignment: blocked.id.clone(),
            ..ClaimConflictRequest::default()
        })
        .await
        .unwrap_err();
    assert_eq!(
        refused.reason(),
        reef_api::error::ASSIGNMENT_BLOCKED,
        "{refused}"
    );
    let refused = client
        .assign_conflict(assign(&repo.id, &blocked.id, TransitionActor::Agent))
        .await
        .unwrap_err();
    assert_eq!(
        refused.reason(),
        reef_api::error::ALLOW_NEEDS_PERSON,
        "{refused}"
    );

    let allowed = client
        .assign_conflict(assign(&repo.id, &blocked.id, TransitionActor::Human))
        .await
        .unwrap()
        .assignment
        .unwrap();
    assert_eq!(
        (allowed.state(), allowed.reason(), allowed.attempts),
        (State::Assigned, Reason::Allowed, 1)
    );
    assert_eq!(allowed.owner.as_ref().unwrap().workspace_id, s.b.id);
    assert!(!allowed.go_ahead_identity_id.is_empty() || allowed.go_ahead_at.is_some());
    assert_eq!(step(client, &s.b).await, ChangeStep::Resolve);
    let _ = s.rebased;
    daemon.stop().await;
}

/// A policy whose permissive gate has no rules, with `notes/**` conflicts in
/// `tier` (2 attempts) and `approve` (3 attempts) as the default.
fn notes_policy(tier: &str) -> String {
    format!(
        "[conflicts]\n\
         tier = \"approve\"\n\
         attempts = 3\n\
         [[conflicts.rule]]\n\
         paths = [\"notes/**\"]\n\
         tier = \"{tier}\"\n\
         attempts = 2\n"
    )
}

fn land(repo: &str, revision: &str) -> LandChangeRequest {
    LandChangeRequest {
        repo: repo.to_owned(),
        revision: revision.to_owned(),
        wait_ms: 60_000,
        ..LandChangeRequest::default()
    }
}

/// Proposes `change` as an agent, the actor `reef propose` declares under a
/// harness.
async fn propose_as_agent(client: &Client, repo: &str, change: &v1::Change, workspace: &Workspace) {
    client
        .transition_change(v1::TransitionChangeRequest {
            repo: repo.to_owned(),
            workspace: workspace.id.clone(),
            revision: change.commit_id.clone(),
            to: v1::LifecycleState::Proposed.into(),
            actor: TransitionActor::Agent.into(),
            ..v1::TransitionChangeRequest::default()
        })
        .await
        .unwrap();
}

async fn main_head(client: &Client, repo: &str) -> v1::Change {
    client
        .get_change(v1::GetChangeRequest {
            repo: repo.to_owned(),
            revision: "main".to_owned(),
            skip_snapshot: true,
            ..v1::GetChangeRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap()
}

/// `a`'s change lands on `main`, then `b`'s change is rebased onto it
/// outside the daemon and conflicts with it; the conflict opens on its
/// owner, `b`'s agent workspace. Returns the open assignment, the
/// conflicted commit and `main`'s head.
async fn conflict_after_a_lands(
    daemon: &TestDaemon,
    repo: &SyntheticRepo,
    file: &str,
) -> (ConflictAssignment, String, String) {
    let client = &daemon.client;
    let a = create(client, &repo.id, "agent-a@test", None).await;
    let b = create(client, &repo.id, "agent-b@test", None).await;
    let a_change = write(client, &a, file, "one\nfrom a\nthree\n").await;
    let b_change = write(client, &b, file, "one\nfrom b\nthree\n").await;
    propose_as_agent(client, &repo.id, &a_change, &a).await;
    let landed = client
        .land_change(land(&repo.id, &a_change.commit_id))
        .await
        .unwrap()
        .landing
        .unwrap();
    assert_eq!(landed.outcome(), Outcome::Landed, "{landed:#?}");
    let main = landed.destination_after;
    let rebased = rebase(&repo.root, &b_change.commit_id, &main);
    let open = the_one(client, &repo.id).await;
    let owner = open.owner.as_ref().unwrap();
    assert_eq!(owner.workspace_id, b.id, "assigned to its owner");
    assert_eq!(owner.actor, "agent", "an agent owns it");
    (open, rebased, main)
}

/// Resolves the open conflict in a workspace of the owner's agent on the
/// conflicted commit, as R3.27's tests do, and returns the resolved change,
/// the closed assignment and its workspace.
async fn resolve_conflict(
    daemon: &TestDaemon,
    repo: &SyntheticRepo,
    open: &ConflictAssignment,
    rebased: &str,
    file: &str,
) -> (v1::Change, ConflictAssignment, Workspace) {
    let client = &daemon.client;
    assert_eq!(open.state(), State::Assigned);
    let owner = open.owner.as_ref().unwrap();
    let fixer = create(client, &repo.id, &owner.agent, Some(rebased)).await;
    let resolved = write(client, &fixer, file, "one\nmerged\nthree\n").await;
    assert!(!resolved.conflict);
    let closed = client
        .get_conflict_assignment(GetConflictAssignmentRequest {
            repo: repo.id.clone(),
            assignment: open.id.clone(),
            ..GetConflictAssignmentRequest::default()
        })
        .await
        .unwrap()
        .assignment
        .unwrap();
    assert_eq!(
        (closed.state(), closed.reason()),
        (State::Closed, Reason::Resolved)
    );
    assert_eq!(closed.closed_commit_id, resolved.commit_id);
    assert_eq!(
        closed.resolved_session_id,
        fixer.provenance.as_ref().unwrap().session_id
    );
    (resolved, closed, fixer)
}

// Test 10: Phase 3's sixth exit criterion. A land conflict resolved by its
// agent owner within its cap enters the proposal flow marked as a
// resolution and lands with no sign-off, passkey or go-ahead.
#[tokio::test(flavor = "multi_thread")]
async fn a_land_resolution_lands() {
    let (daemon, repo) = fixture(&notes_policy("land")).await;
    let client = &daemon.client;
    let (open, rebased, main) = conflict_after_a_lands(&daemon, &repo, "notes/a.md").await;
    let tier = open.tier.as_ref().unwrap();
    assert_eq!(
        (tier.tier(), open.attempts, open.attempt_limit),
        (ConflictTier::Land, 1, 2),
        "assigned to its owner within the cap"
    );
    let (resolved, closed, fixer) =
        resolve_conflict(&daemon, &repo, &open, &rebased, "notes/a.md").await;
    assert_eq!(
        (closed.attempts, closed.attempt_limit),
        (1, 2),
        "resolved within the cap"
    );
    assert!(!closed.approval, "a land resolution needs no approval");

    propose_as_agent(client, &repo.id, &resolved, &fixer).await;
    let proposals = client
        .list_proposals(
            v1::ListProposalsRequest {
                repo: repo.id.clone(),
                ..v1::ListProposalsRequest::default()
            },
            0,
        )
        .await
        .unwrap()
        .items;
    let entry = proposals
        .iter()
        .find(|entry| entry.change_id == resolved.change_id)
        .unwrap();
    let [resolution] = entry.resolutions.as_slice() else {
        panic!("{entry:#?}");
    };
    assert_eq!(resolution.tier(), ConflictTier::Land);
    assert!(!resolution.approval);
    assert_eq!(resolution.resolved_actor, "agent");
    assert_eq!(
        resolution.resolved_agent,
        open.owner.as_ref().unwrap().agent
    );
    let transitions = client
        .list_transitions(
            v1::ListTransitionsRequest {
                repo: repo.id.clone(),
                changes: vec![resolved.change_id.clone()],
                ..v1::ListTransitionsRequest::default()
            },
            0,
        )
        .await
        .unwrap()
        .items;
    let proposed = transitions
        .iter()
        .find(|transition| transition.to() == v1::LifecycleState::Proposed)
        .expect("the proposal transition");
    assert_eq!(
        proposed.actor(),
        TransitionActor::Agent,
        "proposed as an agent"
    );

    let landing = client
        .land_change(land(&repo.id, &resolved.commit_id))
        .await
        .unwrap()
        .landing
        .unwrap();
    assert_eq!(landing.outcome(), Outcome::Landed, "{landing:#?}");
    assert_eq!(landing.destination, "main");
    assert_ne!(main, landing.destination_after);
    let head = main_head(client, &repo.id).await;
    assert_eq!(head.commit_id, landing.destination_after);
    assert_eq!(head.tree_id, resolved.tree_id, "the resolution's tree");
    assert!(!head.conflict, "{head:#?}");
    let evaluation = landing.changes[0].evaluation.as_ref().unwrap();
    assert_eq!(
        evaluation.decision(),
        PolicyDecision::Allow,
        "{evaluation:#?}"
    );
    let summary = evaluation.input.as_ref().unwrap();
    assert_eq!(
        (summary.resolutions, summary.evidence),
        (1, 0),
        "the resolution is in the gate's input with no evidence"
    );
    // The sibling test pins that the rule blocks without a person's
    // sign-off; here it is not applicable because none is needed.
    let rule = evaluation
        .rules
        .iter()
        .find(|rule| rule.name == "builtin:resolution")
        .expect("builtin:resolution");
    assert_eq!(
        rule.status(),
        RuleStatus::NotApplicable,
        "nothing to ask a person for: {rule:#?}"
    );
    daemon.stop().await;
}

// Test 9: the same scene with the rule at approve does not land without a
// person's sign-off; an agent's does not count, a person's lands it.
#[tokio::test(flavor = "multi_thread")]
async fn an_approve_resolution_needs_a_signoff() {
    let (daemon, repo) = fixture(&notes_policy("approve")).await;
    let client = &daemon.client;
    let (open, rebased, main) = conflict_after_a_lands(&daemon, &repo, "notes/a.md").await;
    let tier = open.tier.as_ref().unwrap();
    assert_eq!(
        (tier.tier(), open.attempts, open.attempt_limit),
        (ConflictTier::Approve, 1, 2)
    );
    let (resolved, closed, fixer) =
        resolve_conflict(&daemon, &repo, &open, &rebased, "notes/a.md").await;
    assert_eq!(
        (closed.attempts, closed.attempt_limit),
        (1, 2),
        "resolved within the cap"
    );
    assert!(closed.approval, "an approve resolution needs approval");
    propose_as_agent(client, &repo.id, &resolved, &fixer).await;

    let blocked = client
        .land_change(land(&repo.id, &resolved.commit_id))
        .await
        .unwrap()
        .landing
        .unwrap();
    assert_eq!(
        (blocked.outcome(), blocked.reason()),
        (Outcome::Blocked, LandingReason::Policy),
        "{blocked:#?}"
    );
    let evaluation = blocked.changes[0].evaluation.as_ref().unwrap();
    assert_eq!(evaluation.decision(), PolicyDecision::Block);
    assert_eq!(
        evaluation.input.as_ref().unwrap().resolutions,
        1,
        "the resolution is in the gate's input"
    );
    let rule = evaluation
        .rules
        .iter()
        .find(|rule| rule.name == "builtin:resolution")
        .expect("builtin:resolution");
    assert_eq!(rule.status(), RuleStatus::Unsatisfied);
    assert!(
        rule.message.contains("sign-off from a person"),
        "{}",
        rule.message
    );
    assert_eq!(main_head(client, &repo.id).await.commit_id, main);

    sign_off(client, &repo.id, "alice", Actor::Agent, &resolved).await;
    let still = client
        .land_change(land(&repo.id, &resolved.commit_id))
        .await
        .unwrap()
        .landing
        .unwrap();
    assert_eq!(still.outcome(), Outcome::Blocked, "an agent's sign-off");
    assert_eq!(main_head(client, &repo.id).await.commit_id, main);

    sign_off(client, &repo.id, "alice", Actor::Human, &resolved).await;
    let landing = client
        .land_change(land(&repo.id, &resolved.commit_id))
        .await
        .unwrap()
        .landing
        .unwrap();
    assert_eq!(landing.outcome(), Outcome::Landed, "{landing:#?}");
    let head = main_head(client, &repo.id).await;
    assert_eq!(head.commit_id, landing.destination_after);
    assert_eq!(head.tree_id, resolved.tree_id);
    daemon.stop().await;
}

// Tests 8 to 13: the input names the conflict's paths and verified sides;
// a rule by path decides; a `land` resolution lands with nothing more, an
// `approve` one needs a person's sign-off (an agent's does not count), and
// the resolution is listed on its proposal with its conflicted commit.
#[tokio::test(flavor = "multi_thread")]
async fn resolutions_follow_their_tier() {
    let (daemon, repo) = fixture(
        "[conflicts]\ntier = \"approve\"\nattempts = 2\n\
         [[conflicts.rule]]\npaths = [\"docs/**\"]\ntier = \"land\"\nattempts = 5\n",
    )
    .await;
    let client = &daemon.client;

    // The rule for docs: land, 5 attempts.
    let docs = scene(&daemon, &repo, "docs/a.md").await;
    let assignment = the_one(client, &repo.id).await;
    let tier = assignment.tier.clone().unwrap();
    assert_eq!(
        (tier.tier(), tier.attempts, tier.rule, tier.error.as_str()),
        (ConflictTier::Land, 5, Some(0), "")
    );
    assert_eq!(tier.policy_sha256.len(), 64, "{tier:?}");
    let got = client
        .get_conflict(GetConflictRequest {
            repo: repo.id.clone(),
            revision: docs.rebased.clone(),
            policy_input: true,
            skip_snapshot: true,
            ..GetConflictRequest::default()
        })
        .await
        .unwrap();
    let input: serde_json::Value = serde_json::from_str(&got.policy_input).unwrap();
    assert_eq!(input["conflict"]["paths"], serde_json::json!(["docs/a.md"]));
    let sides = input["conflict"]["sides"].as_array().unwrap();
    assert_eq!(sides.len(), 2, "{input}");
    assert!(sides.iter().all(|side| side["actor"] == "agent"), "{input}");
    let fixer = create(client, &repo.id, "agent-b@test", Some(&docs.rebased)).await;
    let resolved = write(client, &fixer, "docs/a.md", "one\nmerged\nthree\n").await;
    assert_eq!(
        resolution_rule(client, &repo.id, &resolved.commit_id).await,
        RuleStatus::NotApplicable,
        "a land resolution needs nothing more"
    );
    for ws in [&docs.b, &fixer] {
        client
            .release_workspace(&repo.id, &ws.id, false, false)
            .await
            .unwrap();
    }
    let open = client
        .list_conflict_assignments(
            ListConflictAssignmentsRequest {
                repo: repo.id.clone(),
                ..ListConflictAssignmentsRequest::default()
            },
            0,
        )
        .await
        .unwrap()
        .items;
    assert_eq!(open, [], "the docs conflict closed");

    // The default: approve. Judged right after the resolving snapshot,
    // before the follower has looked, it is still a resolution (S-234).
    let src = scene(&daemon, &repo, "src.rs").await;
    let assignment = the_one(client, &repo.id).await;
    assert_eq!(
        assignment.tier.as_ref().unwrap().tier(),
        ConflictTier::Approve
    );
    let fixer = create(client, &repo.id, "agent-b@test", Some(&src.rebased)).await;
    let resolved = write(client, &fixer, "src.rs", "one\nmerged\nthree\n").await;
    assert_eq!(
        resolution_rule(client, &repo.id, &resolved.commit_id).await,
        RuleStatus::Unsatisfied
    );
    sign_off(client, &repo.id, "alice", Actor::Agent, &resolved).await;
    assert_eq!(
        resolution_rule(client, &repo.id, &resolved.commit_id).await,
        RuleStatus::Unsatisfied,
        "an agent's sign-off does not approve"
    );
    sign_off(client, &repo.id, "alice", Actor::Human, &resolved).await;
    assert_eq!(
        resolution_rule(client, &repo.id, &resolved.commit_id).await,
        RuleStatus::Satisfied
    );

    // Proposed, it lists the resolution, whose conflicted commit still
    // reads both sides.
    client
        .transition_change(v1::TransitionChangeRequest {
            repo: repo.id.clone(),
            revision: resolved.commit_id.clone(),
            to: v1::LifecycleState::Proposed.into(),
            ..v1::TransitionChangeRequest::default()
        })
        .await
        .unwrap();
    let proposals = client
        .list_proposals(
            v1::ListProposalsRequest {
                repo: repo.id.clone(),
                ..v1::ListProposalsRequest::default()
            },
            0,
        )
        .await
        .unwrap()
        .items;
    let entry = proposals
        .iter()
        .find(|entry| entry.change_id == resolved.change_id)
        .unwrap();
    let [resolution] = entry.resolutions.as_slice() else {
        panic!("{entry:#?}");
    };
    assert_eq!(resolution.tier(), ConflictTier::Approve);
    assert!(resolution.approval);
    assert_eq!(resolution.resolved_actor, "agent");
    let sides = client
        .get_conflict(GetConflictRequest {
            repo: repo.id.clone(),
            revision: resolution.conflicted_commit_id.clone(),
            skip_snapshot: true,
            ..GetConflictRequest::default()
        })
        .await
        .unwrap()
        .conflict
        .unwrap();
    assert_eq!(sides.files[0].path, "src.rs");
    daemon.stop().await;
}

// Test 7: a policy change on `main` changes an open conflict's tier at the
// next look without taking it from its owner; the next hand-off obeys it.
// An invalid policy is `ask`, with the error.
#[tokio::test(flavor = "multi_thread")]
async fn policy_changes_refresh_the_tier() {
    let (daemon, repo) = fixture("[conflicts]\ntier = \"land\"\n").await;
    let client = &daemon.client;
    let s = scene(&daemon, &repo, "conflict.txt").await;
    let open = the_one(client, &repo.id).await;
    assert_eq!(open.tier.as_ref().unwrap().tier(), ConflictTier::Land);
    assert_eq!(open.state(), State::Assigned);

    policy_on_main(
        client,
        &repo,
        &format!("{OWNERS}[conflicts]\ntier = \"ask\"\n"),
    )
    .await;
    let refreshed = the_one(client, &repo.id).await;
    assert_eq!(refreshed.tier.as_ref().unwrap().tier(), ConflictTier::Ask);
    assert_eq!(refreshed.state(), State::Assigned, "its attempt goes on");

    client
        .release_conflict(ReleaseConflictRequest {
            repo: repo.id.clone(),
            workspace: s.b.id.clone(),
            reason: "handing back".to_owned(),
            ..ReleaseConflictRequest::default()
        })
        .await
        .unwrap();
    let released = the_one(client, &repo.id).await;
    assert_eq!(
        (released.state(), released.reason()),
        (State::Blocked, Reason::Ask)
    );

    policy_on_main(client, &repo, "version = 1\n[conflicts]\ntier = \"nope\"\n").await;
    let invalid = the_one(client, &repo.id).await;
    let tier = invalid.tier.unwrap();
    assert_eq!(tier.tier(), ConflictTier::Ask);
    assert!(tier.error.contains("invalid"), "{tier:?}");
    daemon.stop().await;
}

/// Two workspaces write `files` from one base; the second change is
/// rebased onto the first; the conflicted commit.
async fn conflict_on(daemon: &TestDaemon, repo: &SyntheticRepo, files: &[&str]) -> String {
    let client = &daemon.client;
    let a = create(client, &repo.id, "agent-a@test", None).await;
    let b = create(client, &repo.id, "agent-b@test", None).await;
    let mut a_commit = String::new();
    let mut b_commit = String::new();
    for file in files {
        a_commit = write(client, &a, file, "one\nfrom a\nthree\n")
            .await
            .commit_id;
        b_commit = write(client, &b, file, "one\nfrom b\nthree\n")
            .await
            .commit_id;
    }
    rebase(&repo.root, &b_commit, &a_commit)
}

// Review finding 1 (S-230): resolving the strict paths first narrows the
// conflict to a `land` rule; the tier stays the strictest it had, so the
// resolution still needs a person's sign-off.
#[tokio::test(flavor = "multi_thread")]
async fn a_partial_resolution_keeps_the_strictest_tier() {
    let (daemon, repo) = fixture(
        "[conflicts]\ntier = \"land\"\n[[conflicts.rule]]\npaths = [\"infra/**\"]\ntier = \"approve\"\n",
    )
    .await;
    let client = &daemon.client;
    let rebased = conflict_on(&daemon, &repo, &["infra/a.txt", "docs/b.txt"]).await;
    let open = the_one(client, &repo.id).await;
    assert_eq!(open.tier.as_ref().unwrap().tier(), ConflictTier::Approve);
    let fixer = create(client, &repo.id, "agent-b@test", Some(&rebased)).await;
    write(client, &fixer, "infra/a.txt", "one\nmerged\nthree\n").await;
    let partial = the_one(client, &repo.id).await;
    assert_eq!(partial.files_total, 1);
    assert_eq!(partial.tier.as_ref().unwrap().tier(), ConflictTier::Approve);
    let resolved = write(client, &fixer, "docs/b.txt", "one\nmerged\nthree\n").await;
    assert!(!resolved.conflict);
    assert_eq!(
        resolution_rule(client, &repo.id, &resolved.commit_id).await,
        RuleStatus::Unsatisfied
    );
    daemon.stop().await;
}

// Review finding 2 and test 11 (S-230): an agent that edits an `ask`
// conflict anyway cannot unblock it by narrowing it, and its resolution,
// made while blocked, needs a person's sign-off.
#[tokio::test(flavor = "multi_thread")]
async fn ignoring_an_ask_block_needs_a_signoff() {
    let (daemon, repo) = fixture(
        "[conflicts]\ntier = \"land\"\n[[conflicts.rule]]\npaths = [\"infra/**\"]\ntier = \"ask\"\n",
    )
    .await;
    let client = &daemon.client;
    let rebased = conflict_on(&daemon, &repo, &["infra/a.txt", "docs/b.txt"]).await;
    let open = the_one(client, &repo.id).await;
    assert_eq!((open.state(), open.reason()), (State::Blocked, Reason::Ask));
    let fixer = create(client, &repo.id, "agent-b@test", Some(&rebased)).await;
    write(client, &fixer, "infra/a.txt", "one\nmerged\nthree\n").await;
    let partial = the_one(client, &repo.id).await;
    assert_eq!(
        (partial.state(), partial.tier.as_ref().unwrap().tier()),
        (State::Blocked, ConflictTier::Ask),
        "still waits for a person"
    );
    let resolved = write(client, &fixer, "docs/b.txt", "one\nmerged\nthree\n").await;
    assert_eq!(
        resolution_rule(client, &repo.id, &resolved.commit_id).await,
        RuleStatus::Unsatisfied
    );
    daemon.stop().await;
}

/// A help request about `ws`'s conflict, as `reef here`'s `next` asks it:
/// reason CONFLICT, naming `assignment`, only while it is blocked.
fn conflict_question(repo: &str, ws: &Workspace, assignment: &str) -> CreateCommentRequest {
    CreateCommentRequest {
        repo: repo.to_owned(),
        workspace: ws.id.clone(),
        revision: "@".to_owned(),
        kind: CommentKind::HelpRequest.into(),
        text: "The policy says to ask before resolving conflict.txt.".to_owned(),
        help: Some(HelpInput {
            reason: HelpReason::Conflict.into(),
            tried: "Nothing: the conflict's policy tier is ask, so I may not attempt it."
                .to_owned(),
            conflict: assignment.to_owned(),
            while_blocked: true,
            ..HelpInput::default()
        }),
        ..CreateCommentRequest::default()
    }
}

/// Asks [`conflict_question`] about `ws`'s blocked conflict.
async fn ask_about_the_conflict(client: &Client, repo: &str, ws: &Workspace) -> v1::Comment {
    let stepped = read_workspace(client, ws).await;
    assert_eq!(stepped.step(), ChangeStep::Ask);
    client
        .create_comment(conflict_question(repo, ws, &stepped.conflict_assignment_id))
        .await
        .unwrap()
        .comment
        .unwrap()
}

/// `id`'s help request, as `GetComment` reads it.
async fn help_of(client: &Client, repo: &str, id: &str) -> v1::HelpRequest {
    client
        .get_comment(GetCommentRequest {
            repo: repo.to_owned(),
            id: id.to_owned(),
        })
        .await
        .unwrap()
        .comment
        .unwrap()
        .help
        .unwrap()
}

// The seam with R3.32: a blocked conflict's step names its assignment and
// why it waits, and a help request about that assignment (`reef ask
// --reason conflict --conflict asg_…`) is accepted. While the session waits
// on it the step is AWAIT_HELP; once it takes the answer the conflict asks
// again, since an answer does not unblock it, but names the answered help
// request, so `reef here` waits for a person instead of asking again
// (review of the merge, finding 2).
#[tokio::test(flavor = "multi_thread")]
async fn a_blocked_conflict_asks_for_help_about_its_assignment() {
    let (daemon, repo) = fixture("[conflicts]\ntier = \"ask\"\n").await;
    let client = &daemon.client;
    let s = scene(&daemon, &repo, "conflict.txt").await;
    let blocked = the_one(client, &repo.id).await;
    let ws = read_workspace(client, &s.b).await;
    assert_eq!(ws.step(), ChangeStep::Ask);
    assert_eq!(ws.conflict_assignment_id, blocked.id);
    assert_eq!(ws.conflict_block_reason(), Reason::Ask);
    assert_eq!(ws.help_request_id, "", "nothing asked yet");

    let asked = ask_about_the_conflict(client, &repo.id, &s.b).await;
    let help = asked.help.as_ref().unwrap();
    assert_eq!(
        (help.reason(), help.assignment_id.as_str()),
        (HelpReason::Conflict, blocked.id.as_str())
    );
    assert_eq!(help.conflict_id, blocked.conflict_id);
    let waiting = read_workspace(client, &s.b).await;
    assert_eq!(waiting.step(), ChangeStep::AwaitHelp);
    assert_eq!(waiting.help_request_id, asked.id);
    assert_eq!(waiting.conflict_assignment_id, "");

    // A person answers from outside the workspace, and the session takes it.
    client
        .create_comment(CreateCommentRequest {
            repo: repo.id.clone(),
            revision: waiting.commit_id.clone(),
            kind: CommentKind::Instruction.into(),
            text: "Leave it; I will look at it after lunch.".to_owned(),
            reply_to: asked.id.clone(),
            ..CreateCommentRequest::default()
        })
        .await
        .unwrap();
    assert_eq!(step(client, &s.b).await, ChangeStep::AwaitHelp);
    let taken = client
        .claim_instruction(ClaimInstructionRequest {
            workspace: s.b.id.clone(),
            ..ClaimInstructionRequest::default()
        })
        .await
        .unwrap()
        .comment
        .unwrap();
    assert_eq!(taken.reply_to, asked.id);
    let after = read_workspace(client, &s.b).await;
    assert_eq!(after.step(), ChangeStep::Ask);
    assert_eq!(after.conflict_assignment_id, blocked.id);
    assert_eq!(
        after.help_request_id, asked.id,
        "the answered help request is named, so the agent waits for a person"
    );
    // Fix review B: a person's priority change leaves it blocked, and is no
    // new question.
    let bumped = client
        .assign_conflict(AssignConflictRequest {
            repo: repo.id.clone(),
            assignment: blocked.id.clone(),
            priority: Some(5),
            actor: TransitionActor::Human.into(),
            ..AssignConflictRequest::default()
        })
        .await
        .unwrap()
        .assignment
        .unwrap();
    assert_eq!((bumped.state(), bumped.priority), (State::Blocked, 5));
    let bumped_ws = read_workspace(client, &s.b).await;
    assert_eq!(
        (bumped_ws.step(), bumped_ws.help_request_id.as_str()),
        (ChangeStep::Ask, asked.id.as_str())
    );
    daemon.stop().await;
}

// Review of the merge, finding 1: a person who allows a blocked conflict
// while the agent's help request about it is open, without answering it,
// withdraws that help request (cause CONFLICT_UNBLOCKED, in an operation of
// its own on the change), so the agent resolves instead of waiting for an
// answer that will not come.
#[tokio::test(flavor = "multi_thread")]
async fn allowing_a_blocked_conflict_withdraws_the_help_request_about_it() {
    let (daemon, repo) = fixture("[conflicts]\ntier = \"ask\"\n").await;
    let client = &daemon.client;
    let s = scene(&daemon, &repo, "conflict.txt").await;
    let blocked = the_one(client, &repo.id).await;
    let asked = ask_about_the_conflict(client, &repo.id, &s.b).await;
    assert_eq!(step(client, &s.b).await, ChangeStep::AwaitHelp);

    let allowed = client
        .assign_conflict(assign(&repo.id, &blocked.id, TransitionActor::Human))
        .await
        .unwrap()
        .assignment
        .unwrap();
    assert_eq!(allowed.state(), State::Assigned);
    let after = read_workspace(client, &s.b).await;
    assert_eq!(after.step(), ChangeStep::Resolve);
    assert_eq!(after.help_request_id, "");

    let help = help_of(client, &repo.id, &asked.id).await;
    assert_eq!(
        (help.state(), help.cause()),
        (HelpState::Withdrawn, InstructionCause::ConflictUnblocked)
    );
    let recorded: Vec<v1::CommentEvent> = client
        .list_operations_page(ListOperationsRequest {
            repo: repo.id.clone(),
            filter: Some(OperationFilter {
                changes: vec![asked.change_id.clone()],
                kinds: vec![OperationKind::Comment.into()],
                ..OperationFilter::default()
            }),
            page_size: 100,
            ..ListOperationsRequest::default()
        })
        .await
        .unwrap()
        .operations
        .into_iter()
        .flat_map(|operation| operation.comments)
        .filter(|event| event.comment_id == asked.id)
        .collect();
    assert!(
        recorded.iter().any(|event| event.event == "withdraw"
            && event.cause() == InstructionCause::ConflictUnblocked
            && event.help_from() == HelpState::Open
            && event.help_to() == HelpState::Withdrawn),
        "{recorded:?}"
    );
    daemon.stop().await;
}

// Fix review A: `reef here` said `ask`, then a person allowed the conflict
// before the agent asked. The question `next` asks (`while_blocked`) is
// refused, so the agent resolves instead of waiting on a help request
// nobody will withdraw.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_asked_after_an_allow_is_refused() {
    let (daemon, repo) = fixture("[conflicts]\ntier = \"ask\"\n").await;
    let client = &daemon.client;
    let s = scene(&daemon, &repo, "conflict.txt").await;
    let blocked = the_one(client, &repo.id).await;
    let stale = read_workspace(client, &s.b).await;
    assert_eq!(stale.step(), ChangeStep::Ask);
    client
        .assign_conflict(assign(&repo.id, &blocked.id, TransitionActor::Human))
        .await
        .unwrap();
    let refused = client
        .create_comment(conflict_question(
            &repo.id,
            &s.b,
            &stale.conflict_assignment_id,
        ))
        .await
        .unwrap_err();
    assert_eq!(
        refused.reason(),
        reef_api::error::CONFLICT_NOT_BLOCKED,
        "{refused}"
    );
    assert_eq!(step(client, &s.b).await, ChangeStep::Resolve);
    daemon.stop().await;
}

// Fix review C: an unblock whose withdrawal never ran (a crash after its
// rows committed) is caught by the sweep's reconcile at start.
#[tokio::test(flavor = "multi_thread")]
async fn reconcile_withdraws_a_help_request_an_unblock_missed() {
    Box::pin(reconcile_withdraws_after_an_unblock_stamped(|_| {
        reef_daemon::model::Timestamp::now()
    }))
    .await;
}

// #335 review, finding 3: an event's time is taken before it commits, so an
// unblock that commits after the help request was asked can carry an
// earlier time. Reconcile orders them by commit (event seq) and still
// withdraws it.
#[tokio::test(flavor = "multi_thread")]
async fn reconcile_orders_an_unblock_by_commit_not_time() {
    Box::pin(reconcile_withdraws_after_an_unblock_stamped(|asked| {
        reef_daemon::model::Timestamp(asked.created_at.0 - 1_000)
    }))
    .await;
}

/// Asks about a blocked conflict, then writes a person's allow as
/// `record_and_announce` writes it, its event stamped `at(the help
/// request)`, with nothing after: what a crash before the withdrawal leaves.
/// The restarted daemon's reconcile withdraws the help request.
async fn reconcile_withdraws_after_an_unblock_stamped(
    at: impl FnOnce(&reef_daemon::db::CommentRow) -> reef_daemon::model::Timestamp,
) {
    let (daemon, repo) = fixture("[conflicts]\ntier = \"ask\"\n").await;
    let client = &daemon.client;
    let s = scene(&daemon, &repo, "conflict.txt").await;
    assert_eq!(the_one(client, &repo.id).await.state(), State::Blocked);
    let asked = ask_about_the_conflict(client, &repo.id, &s.b).await;
    let repo_id: reef_daemon::model::RepoId = repo.id.parse().unwrap();
    let db = &daemon.handle.state().db;
    let row = db
        .assignment_of_change(repo_id, &asked.change_id)
        .unwrap()
        .unwrap();
    assert_eq!(row.state, "blocked");
    let at = at(&db.comment(repo_id, &asked.id).unwrap().unwrap());
    let mut next = row.clone();
    "assigned".clone_into(&mut next.state);
    "allowed".clone_into(&mut next.reason);
    next.events += 1;
    next.updated_at = at;
    let event = reef_daemon::db::AssignmentEventRow {
        repo_id,
        id: "cae_00000000000000c1".to_owned(),
        seq: 0,
        assignment_id: row.id.clone(),
        change_id: row.change_id.clone(),
        conflict_id: row.conflict_id.clone(),
        from_state: Some("blocked".to_owned()),
        to_state: "assigned".to_owned(),
        reason: "allowed".to_owned(),
        owner: next.owner.clone(),
        from_workspace_id: None,
        priority: next.priority,
        note: None,
        by_actor: "human".to_owned(),
        by_agent: None,
        by_identity_id: None,
        by_session_id: None,
        by_remote_token: None,
        at,
        by_web_session: None,
    };
    db.record_assignments(repo_id, vec![(next, event)]).unwrap();
    assert_eq!(
        help_of(client, &repo.id, &asked.id).await.state(),
        HelpState::Open
    );

    let daemon = daemon.restart().await;
    let client = &daemon.client;
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let help = loop {
        let help = help_of(client, &repo.id, &asked.id).await;
        if help.state() != HelpState::Open || std::time::Instant::now() > deadline {
            break help;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(
        (help.state(), help.cause()),
        (HelpState::Withdrawn, InstructionCause::ConflictUnblocked)
    );
    assert_eq!(step(client, &s.b).await, ChangeStep::Resolve);
    daemon.stop().await;
}

// #335 review, finding 2: the answered help request is named only until
// the conflict enters BLOCKED again. Asked, answered and taken, then
// allowed; its one attempt is used up and it is blocked again, so `ask`
// names no help request and `next` asks a person again instead of watching
// for a move that will not come.
#[tokio::test(flavor = "multi_thread")]
async fn a_conflict_blocked_again_asks_again() {
    let (daemon, repo) = fixture("[conflicts]\ntier = \"ask\"\nattempts = 1\n").await;
    let client = &daemon.client;
    let s = scene(&daemon, &repo, "conflict.txt").await;
    let blocked = the_one(client, &repo.id).await;
    let asked = ask_about_the_conflict(client, &repo.id, &s.b).await;
    let waiting = read_workspace(client, &s.b).await;
    client
        .create_comment(CreateCommentRequest {
            repo: repo.id.clone(),
            revision: waiting.commit_id.clone(),
            kind: CommentKind::Instruction.into(),
            text: "I will allow it; try once.".to_owned(),
            reply_to: asked.id.clone(),
            ..CreateCommentRequest::default()
        })
        .await
        .unwrap();
    client
        .claim_instruction(ClaimInstructionRequest {
            workspace: s.b.id.clone(),
            ..ClaimInstructionRequest::default()
        })
        .await
        .unwrap();
    let answered = read_workspace(client, &s.b).await;
    assert_eq!(
        (answered.step(), answered.help_request_id.as_str()),
        (ChangeStep::Ask, asked.id.as_str())
    );

    let allowed = client
        .assign_conflict(assign(&repo.id, &blocked.id, TransitionActor::Human))
        .await
        .unwrap()
        .assignment
        .unwrap();
    assert_eq!((allowed.state(), allowed.attempts), (State::Assigned, 1));
    client
        .release_conflict(ReleaseConflictRequest {
            repo: repo.id.clone(),
            workspace: s.b.id.clone(),
            reason: "could not resolve it".to_owned(),
            ..ReleaseConflictRequest::default()
        })
        .await
        .unwrap();
    let again = the_one(client, &repo.id).await;
    assert_eq!(
        (again.state(), again.reason()),
        (State::Blocked, Reason::Attempts)
    );
    let ws = read_workspace(client, &s.b).await;
    assert_eq!(
        (ws.step(), ws.conflict_block_reason()),
        (ChangeStep::Ask, Reason::Attempts)
    );
    assert_eq!(
        ws.help_request_id, "",
        "the old answer is not this block's: ask again"
    );
    daemon.stop().await;
}

// Fix review of #335, F4: an unblock's withdrawal that runs late (it waits
// for GC's create lock after the assignment lock is dropped) leaves alone a
// help request asked after it, about a later block, as reconcile does.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_withdrawal_leaves_a_later_question() {
    let (daemon, repo) = fixture("[conflicts]\ntier = \"ask\"\n").await;
    let client = &daemon.client;
    let s = scene(&daemon, &repo, "conflict.txt").await;
    let blocked = the_one(client, &repo.id).await;
    let asked = ask_about_the_conflict(client, &repo.id, &s.b).await;
    let repo_id: reef_daemon::model::RepoId = repo.id.parse().unwrap();
    let state = daemon.handle.state();
    let seen = state
        .db
        .comment(repo_id, &asked.id)
        .unwrap()
        .unwrap()
        .help
        .unwrap()
        .assignment_seq
        .unwrap();
    let earlier = [(asked.change_id.clone(), blocked.id.clone(), seen)];
    reef_daemon::comments::after_unblocked(state, repo_id, &earlier)
        .await
        .unwrap();
    assert_eq!(
        help_of(client, &repo.id, &asked.id).await.state(),
        HelpState::Open,
        "asked after that unblock"
    );
    let later = [(asked.change_id.clone(), blocked.id.clone(), seen + 1)];
    reef_daemon::comments::after_unblocked(state, repo_id, &later)
        .await
        .unwrap();
    assert_eq!(
        help_of(client, &repo.id, &asked.id).await.state(),
        HelpState::Withdrawn
    );
    daemon.stop().await;
}

// R3.35 test 5 (S-334, S-336): a person's takeover through the page is
// theirs, at the conflict they saw, recorded with the page's session; the
// page cannot name a workspace or act as an agent; the socket still takes.
#[expect(
    clippy::too_many_lines,
    reason = "one scenario in order: each refusal, the takeover, the give-back and the socket"
)]
#[tokio::test(flavor = "multi_thread")]
async fn a_web_takeover_is_a_persons_and_audited() {
    let (daemon, repo) = fixture("").await;
    let client = &daemon.client;
    let s = scene(&daemon, &repo, "conflict.txt").await;
    let open = the_one(client, &repo.id).await;
    assert_eq!(open.state(), State::Assigned);
    let page = Page::open(client).await;
    let take = v1::assign_conflict_request::Target::Take(true);

    for refused in [
        AssignConflictRequest {
            repo: repo.id.clone(),
            assignment: open.id.clone(),
            target: Some(take.clone()),
            ..AssignConflictRequest::default()
        },
        web_assign(
            &repo.id,
            &open.id,
            &open.conflict_id,
            v1::assign_conflict_request::Target::Workspace(s.b.id.clone()),
        ),
        AssignConflictRequest {
            actor: TransitionActor::Agent.into(),
            ..web_assign(&repo.id, &open.id, &open.conflict_id, take.clone())
        },
    ] {
        let status = page
            .conflicts()
            .assign_conflict(refused.clone())
            .await
            .unwrap_err();
        assert_eq!(status.code(), tonic::Code::PermissionDenied, "{refused:?}");
        assert_eq!(reason(&status), "WEB_ACCESS_DENIED");
        assert_eq!(rule(&status), "assign");
    }

    let stale = page
        .conflicts()
        .assign_conflict(web_assign(&repo.id, &open.id, "cfl_0000", take.clone()))
        .await
        .unwrap_err();
    assert_eq!(stale.code(), tonic::Code::FailedPrecondition);
    assert_eq!(reason(&stale), "CONFLICT_CHANGED");

    let taken = page
        .conflicts()
        .assign_conflict(web_assign(
            &repo.id,
            &open.id,
            &open.conflict_id,
            take.clone(),
        ))
        .await
        .unwrap()
        .into_inner()
        .assignment
        .unwrap();
    assert_eq!(
        (taken.state(), taken.reason()),
        (State::Taken, Reason::Taken)
    );
    let events = events_of(client, &repo.id, &open.id).await;
    let last = events.last().unwrap();
    assert_eq!(last.by_actor(), TransitionActor::Human, "{last:?}");
    assert_eq!(
        last.web.as_ref().map(|web| web.session.as_str()),
        Some(page.session_id().as_str())
    );
    assert_eq!(last.by_remote_token, "");

    let operations = client
        .list_operations_page(ListOperationsRequest {
            repo: repo.id.clone(),
            filter: Some(OperationFilter {
                changes: vec![open.change_id.clone()],
                kinds: vec![OperationKind::ConflictAssignment.into()],
                ..OperationFilter::default()
            }),
            page_size: 100,
            ..ListOperationsRequest::default()
        })
        .await
        .unwrap()
        .operations;
    let newest = operations.first().expect("the takeover's operation");
    assert_eq!(newest.kind(), OperationKind::ConflictAssignment);
    assert_eq!(
        newest.web.as_ref().map(|web| web.session.as_str()),
        Some(page.session_id().as_str())
    );

    let with_workspace = page
        .conflicts()
        .release_conflict(ReleaseConflictRequest {
            repo: repo.id.clone(),
            assignment: open.id.clone(),
            workspace: s.b.id.clone(),
            ..ReleaseConflictRequest::default()
        })
        .await
        .unwrap_err();
    assert_eq!(with_workspace.code(), tonic::Code::PermissionDenied);
    assert_eq!(reason(&with_workspace), "WEB_ACCESS_DENIED");
    assert_eq!(rule(&with_workspace), "give_back");

    let given_back = page
        .conflicts()
        .release_conflict(ReleaseConflictRequest {
            repo: repo.id.clone(),
            assignment: open.id.clone(),
            ..ReleaseConflictRequest::default()
        })
        .await
        .unwrap()
        .into_inner()
        .assignment
        .unwrap();
    assert_eq!(
        (given_back.state(), given_back.reason()),
        (State::Queued, Reason::Released)
    );
    let events = events_of(client, &repo.id, &open.id).await;
    assert_eq!(
        events
            .last()
            .unwrap()
            .web
            .as_ref()
            .map(|web| web.session.as_str()),
        Some(page.session_id().as_str())
    );

    let socket_taken = client
        .assign_conflict(AssignConflictRequest {
            repo: repo.id.clone(),
            assignment: open.id.clone(),
            target: Some(take),
            ..AssignConflictRequest::default()
        })
        .await
        .unwrap()
        .assignment
        .unwrap();
    assert_eq!(socket_taken.state(), State::Taken);
    let events = events_of(client, &repo.id, &open.id).await;
    assert!(events.last().unwrap().web.is_none(), "{events:#?}");
    daemon.stop().await;
}

// R3.35 test 6 (S-334): a page's go-ahead grants an `ask` conflict's first
// attempt, recorded with the page's session, and more attempts when it is
// out of them.
#[tokio::test(flavor = "multi_thread")]
async fn a_web_go_ahead_unblocks_an_ask_conflict() {
    let (daemon, repo) = fixture("[conflicts]\ntier = \"ask\"\nattempts = 1\n").await;
    let client = &daemon.client;
    let s = scene(&daemon, &repo, "conflict.txt").await;
    let blocked = the_one(client, &repo.id).await;
    assert_eq!(
        (
            blocked.state(),
            blocked.reason(),
            blocked.attempts,
            blocked.attempt_limit
        ),
        (State::Blocked, Reason::Ask, 0, 1)
    );
    let page = Page::open(client).await;

    let allowed = page
        .conflicts()
        .assign_conflict(web_assign(
            &repo.id,
            &blocked.id,
            &blocked.conflict_id,
            v1::assign_conflict_request::Target::Allow(true),
        ))
        .await
        .unwrap()
        .into_inner()
        .assignment
        .unwrap();
    assert_eq!((allowed.state(), allowed.attempts), (State::Assigned, 1));
    assert_eq!(allowed.owner.as_ref().unwrap().workspace_id, s.b.id);
    let default_person = daemon
        .handle
        .state()
        .identity
        .default_id()
        .unwrap()
        .to_owned();
    assert_eq!(allowed.go_ahead_identity_id, default_person);
    let events = events_of(client, &repo.id, &blocked.id).await;
    assert_eq!(
        events
            .last()
            .unwrap()
            .web
            .as_ref()
            .map(|web| web.session.as_str()),
        Some(page.session_id().as_str())
    );

    client
        .release_conflict(ReleaseConflictRequest {
            repo: repo.id.clone(),
            workspace: s.b.id.clone(),
            ..ReleaseConflictRequest::default()
        })
        .await
        .unwrap();
    let out = the_one(client, &repo.id).await;
    assert_eq!(
        (out.state(), out.reason()),
        (State::Blocked, Reason::Attempts)
    );

    let retried = page
        .conflicts()
        .assign_conflict(AssignConflictRequest {
            attempts: Some(2),
            ..web_assign(
                &repo.id,
                &out.id,
                &out.conflict_id,
                v1::assign_conflict_request::Target::Allow(true),
            )
        })
        .await
        .unwrap()
        .into_inner()
        .assignment
        .unwrap();
    assert_eq!(retried.attempt_limit, 3);
    daemon.stop().await;
}

// R3.35 test 7: queueing an unowned conflict from the page is a person's
// go-ahead too, recorded with the page's session.
#[tokio::test(flavor = "multi_thread")]
async fn a_web_queue_of_an_unowned_conflict_is_a_go_ahead() {
    let (daemon, repo) = fixture("").await;
    let client = &daemon.client;
    let base = create(client, &repo.id, "base@test", None).await;
    let trunk = base.commit_id.clone();
    let first = commit_outside(&repo.root, &trunk, &[("person.txt", "mine\n")]);
    let second = commit_outside(&repo.root, &trunk, &[("person.txt", "theirs\n")]);
    rebase(&repo.root, &second, &first);
    let unowned = the_one(client, &repo.id).await;
    assert_eq!(
        (unowned.state(), unowned.reason()),
        (State::Unowned, Reason::NoOwner)
    );
    assert!(unowned.owner.is_none());

    let page = Page::open(client).await;
    let queued = page
        .conflicts()
        .assign_conflict(web_assign(
            &repo.id,
            &unowned.id,
            &unowned.conflict_id,
            v1::assign_conflict_request::Target::Queue(true),
        ))
        .await
        .unwrap()
        .into_inner()
        .assignment
        .unwrap();
    assert_eq!(
        (queued.state(), queued.reason()),
        (State::Queued, Reason::Assigned)
    );
    assert_ne!(queued.go_ahead_identity_id, "");
    let events = events_of(client, &repo.id, &unowned.id).await;
    assert_eq!(
        events
            .last()
            .unwrap()
            .web
            .as_ref()
            .map(|web| web.session.as_str()),
        Some(page.session_id().as_str())
    );
    daemon.stop().await;
}

// R3.29

/// Asks with reason INTENT about `assignment`, from `ws`: the resolver's
/// escalation.
fn intent_question(repo: &str, ws: &Workspace, assignment: &str) -> CreateCommentRequest {
    CreateCommentRequest {
        repo: repo.to_owned(),
        workspace: ws.id.clone(),
        revision: "@".to_owned(),
        kind: CommentKind::HelpRequest.into(),
        text: "The sides want different retry limits.".to_owned(),
        help: Some(HelpInput {
            reason: HelpReason::Intent.into(),
            tried: "A returns 5, B returns 10.".to_owned(),
            question: "Which retry limit?".to_owned(),
            conflict: assignment.to_owned(),
            ..HelpInput::default()
        }),
        ..CreateCommentRequest::default()
    }
}

/// `ws` escalates `assignment`; the whole response, whose `assignment` is the
/// row afterwards.
async fn escalate(
    client: &Client,
    repo: &str,
    ws: &Workspace,
    assignment: &str,
) -> v1::CreateCommentResponse {
    client
        .create_comment(intent_question(repo, ws, assignment))
        .await
        .unwrap()
}

/// `error`'s detail metadata `key`.
fn metadata(error: &reef_daemon::client::ClientError, key: &str) -> String {
    error.metadata().get(key).cloned().unwrap_or_default()
}

/// A person answers `help` on `revision`, from outside every workspace.
async fn person_answers(
    client: &Client,
    repo: &str,
    revision: &str,
    help: &str,
    text: &str,
) -> v1::CreateCommentResponse {
    client
        .create_comment(CreateCommentRequest {
            repo: repo.to_owned(),
            revision: revision.to_owned(),
            kind: CommentKind::Instruction.into(),
            text: text.to_owned(),
            reply_to: help.to_owned(),
            ..CreateCommentRequest::default()
        })
        .await
        .unwrap()
}

/// The newest `conflict-assignment` operation of `change`.
async fn newest_assignment_operation(client: &Client, repo: &str, change: &str) -> v1::Operation {
    client
        .list_operations_page(ListOperationsRequest {
            repo: repo.to_owned(),
            filter: Some(OperationFilter {
                changes: vec![change.to_owned()],
                kinds: vec![OperationKind::ConflictAssignment.into()],
                ..OperationFilter::default()
            }),
            page_size: 100,
            ..ListOperationsRequest::default()
        })
        .await
        .unwrap()
        .operations
        .into_iter()
        .next()
        .expect("the escalation's operation")
}

// Test 5: the owner escalates a land conflict and it waits whatever its
// tier, an agent's claim is refused naming the reason, and the move is
// announced.
#[tokio::test(flavor = "multi_thread")]
async fn intent_the_resolver_escalates_a_land_conflict() {
    let (daemon, repo) = fixture("[conflicts]\ntier = \"land\"\n").await;
    let client = &daemon.client;
    let s = scene(&daemon, &repo, "conflict.txt").await;
    let open = the_one(client, &repo.id).await;
    assert_eq!(
        (
            open.state(),
            open.tier.as_ref().unwrap().tier(),
            open.attempts
        ),
        (State::Assigned, ConflictTier::Land, 1)
    );
    let response = escalate(client, &repo.id, &s.b, &open.id).await;
    let asked = response.comment.as_ref().unwrap();
    let row = response.assignment.as_ref().unwrap();
    assert_eq!(
        (row.state(), row.reason()),
        (State::Blocked, Reason::Intent)
    );
    let escalation = row.escalation.as_ref().expect("escalated");
    assert_eq!(
        (escalation.help_request_id.as_str(), escalation.escalations),
        (asked.id.as_str(), 1)
    );
    assert_eq!(escalation.answer_id, "");
    assert!(escalation.escalated_at.is_some());
    assert_eq!(row.attempts, 1, "escalating is no attempt");
    assert_eq!(
        row.tier.as_ref().unwrap().tier(),
        ConflictTier::Land,
        "the tier column is untouched"
    );
    assert_eq!(row.owner.as_ref().unwrap().workspace_id, s.b.id);
    assert_eq!(
        help_of(client, &repo.id, &asked.id).await.state(),
        HelpState::Open
    );
    assert_eq!(step(client, &s.b).await, ChangeStep::AwaitHelp);

    let other = create(client, &repo.id, "agent-c@test", None).await;
    let refused = client
        .claim_conflict(ClaimConflictRequest {
            repo: repo.id.clone(),
            workspace: other.id.clone(),
            assignment: open.id.clone(),
            ..ClaimConflictRequest::default()
        })
        .await
        .unwrap_err();
    assert_eq!(refused.reason(), reef_api::error::ASSIGNMENT_BLOCKED);
    assert_eq!(metadata(&refused, "reason"), "intent");

    let announced = newest_assignment_operation(client, &repo.id, &open.change_id).await;
    assert_eq!(announced.kind(), OperationKind::ConflictAssignment);
    daemon.stop().await;
}

// Test 6: only the resolver escalates; anything else is refused before a
// comment is written, and a change with no conflict is refused first.
#[tokio::test(flavor = "multi_thread")]
async fn intent_only_the_resolver_escalates() {
    let (daemon, repo) = fixture("[conflicts]\ntier = \"land\"\n").await;
    let client = &daemon.client;
    let s = scene(&daemon, &repo, "conflict.txt").await;
    let open = the_one(client, &repo.id).await;
    let other = create(client, &repo.id, "agent-c@test", Some(&open.change_id)).await;
    let refused = client
        .create_comment(intent_question(&repo.id, &other, &open.id))
        .await
        .unwrap_err();
    assert_eq!(refused.reason(), reef_api::error::NOT_RESOLVER);
    assert_eq!(metadata(&refused, "state"), "assigned");
    assert_eq!(metadata(&refused, "assignment"), open.id);
    // Released, the conflict is nobody's to resolve until someone claims it.
    client
        .release_conflict(ReleaseConflictRequest {
            repo: repo.id.clone(),
            workspace: s.b.id.clone(),
            ..ReleaseConflictRequest::default()
        })
        .await
        .unwrap();
    assert_eq!(the_one(client, &repo.id).await.state(), State::Queued);
    let refused = client
        .create_comment(intent_question(&repo.id, &other, &open.id))
        .await
        .unwrap_err();
    assert_eq!(refused.reason(), reef_api::error::NOT_RESOLVER);
    assert_eq!(metadata(&refused, "state"), "queued");
    let asked = client
        .list_comments(
            ListCommentsRequest {
                repo: repo.id.clone(),
                changes: vec![open.change_id.clone()],
                ..ListCommentsRequest::default()
            },
            0,
        )
        .await
        .unwrap()
        .items;
    assert_eq!(asked, [], "nothing was written");
    // Only a change with a conflict has anything to escalate.
    let plain = create(client, &repo.id, "agent-d@test", None).await;
    write(client, &plain, "plain.txt", "no conflict here\n").await;
    let mut question = intent_question(&repo.id, &plain, "");
    if let Some(help) = question.help.as_mut() {
        help.conflict.clear();
    }
    let refused = client.create_comment(question).await.unwrap_err();
    assert_eq!(refused.reason(), reef_api::error::NOT_CONFLICTED);
    daemon.stop().await;
}

// Test 7: a policy refresh never lifts the escalation.
#[tokio::test(flavor = "multi_thread")]
async fn intent_a_policy_refresh_keeps_the_escalation() {
    let (daemon, repo) = fixture("[conflicts]\ntier = \"land\"\n").await;
    let client = &daemon.client;
    let s = scene(&daemon, &repo, "conflict.txt").await;
    let open = the_one(client, &repo.id).await;
    escalate(client, &repo.id, &s.b, &open.id).await;
    policy_on_main(
        client,
        &repo,
        &format!("{OWNERS}[conflicts]\ntier = \"approve\"\n"),
    )
    .await;
    let after = the_one(client, &repo.id).await;
    assert_eq!(
        (after.state(), after.reason()),
        (State::Blocked, Reason::Intent)
    );
    assert_eq!(
        after.tier.as_ref().unwrap().tier(),
        ConflictTier::Approve,
        "the refresh ran; the escalation still blocks"
    );
    daemon.stop().await;
}

// Test 8: when the row moves between the question and the escalation, the
// escalation changes nothing and the question stays open.
#[tokio::test(flavor = "multi_thread")]
async fn intent_an_escalation_the_row_outran_changes_nothing() {
    let (daemon, repo) = fixture("[conflicts]\ntier = \"land\"\n").await;
    let client = &daemon.client;
    let s = scene(&daemon, &repo, "conflict.txt").await;
    let open = the_one(client, &repo.id).await;
    // The question without the escalation: the service is what escalates, so
    // writing the help request alone is the instant before it runs.
    let state = daemon.handle.state();
    let repo_id = repo.id.parse().unwrap();
    let workspace = state.db.workspace(s.b.id.parse().unwrap()).unwrap();
    let asked = reef_daemon::comments::create(
        state,
        reef_daemon::comments::CreateRequest {
            repo: repo_id,
            workspace: Some(workspace.clone()),
            user_email: state.settings.user_email().to_owned(),
            root: repo.root.clone(),
            revision: "@".to_owned(),
            expected_commit: String::new(),
            anchor: None,
            reply_to: String::new(),
            kind: Some(reef_daemon::comments::Kind::HelpRequest),
            text: "The sides want different retry limits.".to_owned(),
            actor: None,
            confirm: false,
            ceilings: None,
            agent: None,
            remote: None,
            help: Some(reef_daemon::comments::help::HelpInput {
                reason: reef_daemon::comments::help::Reason::Intent,
                tried: "A returns 5, B returns 10.".to_owned(),
                question: "Which retry limit?".to_owned(),
                conflict: open.id.clone(),
                while_blocked: false,
            }),
            client_session: String::new(),
            web: false,
            device: false,
        },
    )
    .await
    .unwrap()
    .comment;
    // A person takes the conflict before the escalation runs.
    client
        .assign_conflict(AssignConflictRequest {
            repo: repo.id.clone(),
            assignment: open.id.clone(),
            target: Some(v1::assign_conflict_request::Target::Take(true)),
            actor: TransitionActor::Human.into(),
            ..AssignConflictRequest::default()
        })
        .await
        .unwrap();
    let events = events_of(client, &repo.id, &open.id).await;
    let help = state.db.comment(repo_id, &asked.id).unwrap().unwrap();
    let caller = reef_daemon::assign::Caller {
        actor: "agent".to_owned(),
        agent: Some("agent-b@test".to_owned()),
        workspace: Some(s.b.id.clone()),
        ..reef_daemon::assign::Caller::default()
    };
    let outcome =
        reef_daemon::assign::intent::escalate(state, repo_id, Some(&workspace), &help, &caller)
            .await
            .unwrap();
    assert_eq!(outcome.row.state, "taken", "the row as it is now");
    assert!(outcome.op_id.is_none(), "nothing was announced");
    assert_eq!(
        events_of(client, &repo.id, &open.id).await.len(),
        events.len(),
        "no event was recorded"
    );
    let still = help_of(client, &repo.id, &asked.id).await;
    assert_eq!(
        (still.state(), still.reason()),
        (HelpState::Open, HelpReason::Intent),
        "the question stands as an ordinary one about the conflict"
    );
    daemon.stop().await;
}

// Test 9: a person's answer is the go-ahead, and the same attempt goes on.
#[tokio::test(flavor = "multi_thread")]
async fn intent_a_persons_answer_lets_the_resolver_go_on() {
    let (daemon, repo) = fixture("[conflicts]\ntier = \"land\"\n").await;
    let client = &daemon.client;
    let s = scene(&daemon, &repo, "conflict.txt").await;
    let open = the_one(client, &repo.id).await;
    let response = escalate(client, &repo.id, &s.b, &open.id).await;
    let asked = response.comment.clone().unwrap();
    let waiting = read_workspace(client, &s.b).await;
    let answered = person_answers(client, &repo.id, &waiting.commit_id, &asked.id, "Use 10.").await;
    let answer = answered.comment.clone().unwrap();
    let row = answered.assignment.as_ref().expect("the go-ahead");
    assert_eq!(
        (row.state(), row.reason()),
        (State::Assigned, Reason::Allowed)
    );
    assert_eq!(row.owner.as_ref().unwrap().workspace_id, s.b.id);
    assert_eq!(row.attempts, 1, "the same resolver is the same attempt");
    assert!(row.go_ahead_at.is_some());
    assert_eq!(
        row.escalation.as_ref().unwrap().answer_id.as_str(),
        answer.id
    );
    assert_eq!(
        help_of(client, &repo.id, &asked.id).await.state(),
        HelpState::Answered
    );
    // The answer is the instruction the session takes, then it resolves.
    let taken = client
        .claim_instruction(ClaimInstructionRequest {
            workspace: s.b.id.clone(),
            ..ClaimInstructionRequest::default()
        })
        .await
        .unwrap()
        .comment
        .unwrap();
    assert_eq!(taken.reply_to, asked.id);
    assert_eq!(step(client, &s.b).await, ChangeStep::Resolve);
    daemon.stop().await;
}

// Test 10: another agent's answer does not unblock; the session asks again,
// naming its own question.
#[tokio::test(flavor = "multi_thread")]
async fn intent_an_agents_answer_does_not_unblock() {
    let (daemon, repo) = fixture("[conflicts]\ntier = \"land\"\n").await;
    let client = &daemon.client;
    let s = scene(&daemon, &repo, "conflict.txt").await;
    let open = the_one(client, &repo.id).await;
    let response = escalate(client, &repo.id, &s.b, &open.id).await;
    let asked = response.comment.clone().unwrap();
    let other = create(client, &repo.id, "agent-c@test", Some(&open.change_id)).await;
    let agent = client.clone().with_agent("agent-c@test").unwrap();
    let answered = agent
        .create_comment(CreateCommentRequest {
            repo: repo.id.clone(),
            workspace: other.id.clone(),
            revision: "@".to_owned(),
            kind: CommentKind::Instruction.into(),
            text: "Use 5.".to_owned(),
            reply_to: asked.id.clone(),
            ..CreateCommentRequest::default()
        })
        .await
        .unwrap();
    assert!(
        answered.assignment.is_none(),
        "an agent's answer moves no assignment"
    );
    assert_eq!(
        help_of(client, &repo.id, &asked.id).await.state(),
        HelpState::Answered
    );
    let still = the_one(client, &repo.id).await;
    assert_eq!(
        (still.state(), still.reason()),
        (State::Blocked, Reason::Intent)
    );
    client
        .claim_instruction(ClaimInstructionRequest {
            workspace: s.b.id.clone(),
            ..ClaimInstructionRequest::default()
        })
        .await
        .unwrap();
    let after = read_workspace(client, &s.b).await;
    assert_eq!(after.step(), ChangeStep::Ask);
    assert_eq!(after.help_request_id, asked.id);
    assert_eq!(after.conflict_block_reason(), Reason::Intent);
    daemon.stop().await;
}

/// A client through the remote listener with a `write` token linked to
/// `identity`.
async fn writer(daemon: &TestDaemon, identity: &str) -> Client {
    use reef_daemon::client::remote::{RemoteTarget, RemoteUrl, Token};
    use std::time::Instant;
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
    let created = daemon
        .client
        .create_remote_token_for(
            "writer",
            v1::RemoteScope::Write,
            Some(Duration::from_hours(1)),
            identity,
        )
        .await
        .unwrap();
    let target = RemoteTarget {
        name: None,
        url: RemoteUrl {
            host: addr.ip().to_string(),
            port: addr.port(),
        },
        fingerprint: Some(fingerprint),
        token: Some(Token::new(&created.secret)),
    };
    Client::connect_remote(&target).await.unwrap()
}

// Test 11: an answer through the remote listener, even from a write token
// linked to a person, is not the go-ahead.
#[tokio::test(flavor = "multi_thread")]
async fn intent_a_remote_answer_does_not_unblock() {
    let (daemon, repo) = fixture("[conflicts]\ntier = \"land\"\n").await;
    let client = &daemon.client;
    let s = scene(&daemon, &repo, "conflict.txt").await;
    let open = the_one(client, &repo.id).await;
    let response = escalate(client, &repo.id, &s.b, &open.id).await;
    let asked = response.comment.clone().unwrap();
    let remote = writer(&daemon, "alice").await;
    let answered = remote
        .create_comment(CreateCommentRequest {
            repo: repo.id.clone(),
            revision: open.commit_id.clone(),
            kind: CommentKind::Instruction.into(),
            text: "Use 10.".to_owned(),
            reply_to: asked.id.clone(),
            ..CreateCommentRequest::default()
        })
        .await
        .unwrap();
    assert!(
        answered.assignment.is_none(),
        "a write token's answer is not a person's"
    );
    assert_eq!(
        help_of(client, &repo.id, &asked.id).await.state(),
        HelpState::Answered
    );
    let still = the_one(client, &repo.id).await;
    assert_eq!(
        (still.state(), still.reason()),
        (State::Blocked, Reason::Intent)
    );
    daemon.stop().await;
}

// Test 14: withdrawing the question, or letting it expire, never lifts the
// block: only a person does.
#[tokio::test(flavor = "multi_thread")]
async fn intent_withdrawing_the_question_keeps_the_block() {
    let (daemon, repo) = fixture("[conflicts]\ntier = \"land\"\n").await;
    let client = &daemon.client;
    let s = scene(&daemon, &repo, "conflict.txt").await;
    let open = the_one(client, &repo.id).await;
    let response = escalate(client, &repo.id, &s.b, &open.id).await;
    let asked = response.comment.clone().unwrap();
    client
        .withdraw_help_request(v1::WithdrawHelpRequestRequest {
            repo: repo.id.clone(),
            workspace: s.b.id.clone(),
            id: asked.id.clone(),
            summary: "I will choose myself.".to_owned(),
            actor: TransitionActor::Agent.into(),
        })
        .await
        .unwrap();
    assert_eq!(
        help_of(client, &repo.id, &asked.id).await.state(),
        HelpState::Withdrawn
    );
    let still = the_one(client, &repo.id).await;
    assert_eq!(
        (still.state(), still.reason()),
        (State::Blocked, Reason::Intent)
    );
    let ws = read_workspace(client, &s.b).await;
    assert_eq!(ws.step(), ChangeStep::Ask);
    assert_eq!(ws.conflict_block_reason(), Reason::Intent);
    assert_eq!(ws.help_request_id, asked.id);
    daemon.stop().await;
}

// Test 12: a person's allow, with no answer, withdraws the unanswered
// question and lets the resolver go on; the same holds when a restart's
// reconcile is what withdraws it.
#[tokio::test(flavor = "multi_thread")]
async fn intent_allow_without_an_answer_withdraws_the_question() {
    let (daemon, repo) = fixture("[conflicts]\ntier = \"land\"\n").await;
    let client = &daemon.client;
    let s = scene(&daemon, &repo, "conflict.txt").await;
    let open = the_one(client, &repo.id).await;
    let response = escalate(client, &repo.id, &s.b, &open.id).await;
    let asked = response.comment.clone().unwrap();
    let allowed = client
        .assign_conflict(assign(&repo.id, &open.id, TransitionActor::Human))
        .await
        .unwrap()
        .assignment
        .unwrap();
    assert_eq!(
        (allowed.state(), allowed.reason()),
        (State::Assigned, Reason::Allowed)
    );
    let help = help_of(client, &repo.id, &asked.id).await;
    assert_eq!(
        (help.state(), help.cause()),
        (HelpState::Withdrawn, InstructionCause::ConflictUnblocked)
    );
    assert_eq!(step(client, &s.b).await, ChangeStep::Resolve);
    write(client, &s.b, "conflict.txt", "one\nmerged\nthree\n").await;

    // The same, when the withdrawal never ran (a crash after the allow's
    // rows committed): the restarted daemon's reconcile finds it by the
    // help request's reason, `intent`, as well as `conflict`.
    let second = scene(&daemon, &repo, "other.txt").await;
    let next = the_one(client, &repo.id).await;
    assert_ne!(next.id, open.id, "the second scene's conflict");
    let escalated = escalate(client, &repo.id, &second.b, &next.id).await;
    let late = escalated.comment.clone().unwrap();
    let repo_id: reef_daemon::model::RepoId = repo.id.parse().unwrap();
    let db = &daemon.handle.state().db;
    let row = db
        .assignment_of_change(repo_id, &late.change_id)
        .unwrap()
        .unwrap();
    assert_eq!(row.state, "blocked");
    let mut after = row.clone();
    "assigned".clone_into(&mut after.state);
    "allowed".clone_into(&mut after.reason);
    after.events += 1;
    after.go_ahead_at = Some(reef_daemon::model::Timestamp::now());
    let event = reef_daemon::db::AssignmentEventRow {
        repo_id,
        id: "cae_00000000000000c2".to_owned(),
        seq: 0,
        assignment_id: row.id.clone(),
        change_id: row.change_id.clone(),
        conflict_id: row.conflict_id.clone(),
        from_state: Some("blocked".to_owned()),
        to_state: "assigned".to_owned(),
        reason: "allowed".to_owned(),
        owner: after.owner.clone(),
        from_workspace_id: None,
        priority: after.priority,
        note: None,
        by_actor: "human".to_owned(),
        by_agent: None,
        by_identity_id: None,
        by_session_id: None,
        by_remote_token: None,
        at: reef_daemon::model::Timestamp::now(),
        by_web_session: None,
    };
    db.record_assignments(repo_id, vec![(after, event)])
        .unwrap();
    assert_eq!(
        help_of(client, &repo.id, &late.id).await.state(),
        HelpState::Open
    );

    let daemon = daemon.restart().await;
    let client = &daemon.client;
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let withdrawn = loop {
        let help = help_of(client, &repo.id, &late.id).await;
        if help.state() != HelpState::Open || std::time::Instant::now() > deadline {
            break help;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(
        (withdrawn.state(), withdrawn.cause()),
        (HelpState::Withdrawn, InstructionCause::ConflictUnblocked)
    );
    daemon.stop().await;
}

/// `revision`'s evaluation, with the input it saw as JSON.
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

// Test 13: an escalated resolution needs a person's sign-off whatever the
// tier, and the policy input says why. Without the escalation a land
// resolution needs none.
#[tokio::test(flavor = "multi_thread")]
async fn intent_an_escalated_resolution_needs_a_signoff() {
    let (daemon, repo) = fixture("[conflicts]\ntier = \"land\"\n").await;
    let client = &daemon.client;
    let s = scene(&daemon, &repo, "conflict.txt").await;
    let open = the_one(client, &repo.id).await;
    let response = escalate(client, &repo.id, &s.b, &open.id).await;
    let asked = response.comment.clone().unwrap();
    let waiting = read_workspace(client, &s.b).await;
    person_answers(client, &repo.id, &waiting.commit_id, &asked.id, "Use 10.").await;
    let resolved = write(client, &s.b, "conflict.txt", "one\nmerged\nthree\n").await;

    let evaluation = evaluated(client, &repo.id, &resolved.commit_id).await;
    let rule = evaluation
        .rules
        .iter()
        .find(|rule| rule.name == "builtin:resolution")
        .expect("builtin:resolution");
    assert_eq!(rule.status(), RuleStatus::Unsatisfied, "{evaluation:#?}");
    assert!(
        rule.message.contains("asked a person what to build"),
        "{}",
        rule.message
    );
    let input: serde_json::Value = serde_json::from_str(&evaluation.input_json).unwrap();
    assert_eq!(
        input["change"]["resolutions"][0]["escalated"], true,
        "{input}"
    );
    assert_eq!(input["change"]["resolutions"][0]["tier"], "land", "{input}");

    // An agent's sign-off does not count; a person's on the tree does.
    sign_off(client, &repo.id, "alice", Actor::Agent, &resolved).await;
    assert_eq!(
        resolution_rule(client, &repo.id, &resolved.commit_id).await,
        RuleStatus::Unsatisfied
    );
    sign_off(client, &repo.id, "alice", Actor::Human, &resolved).await;
    assert_eq!(
        resolution_rule(client, &repo.id, &resolved.commit_id).await,
        RuleStatus::Satisfied
    );

    // The same scene without the escalation lands with no sign-off.
    let plain = scene(&daemon, &repo, "plain.txt").await;
    let merged = write(client, &plain.b, "plain.txt", "one\nmerged\nthree\n").await;
    assert_eq!(
        resolution_rule(client, &repo.id, &merged.commit_id).await,
        RuleStatus::NotApplicable
    );
    daemon.stop().await;
}

/// `status`'s Reef reason (R3.40's tests' shape), for a device's refusal.
fn status_reason(status: &Status) -> String {
    reef_api::error::detail(status)
        .map(|detail| detail.reason)
        .unwrap_or_default()
}

/// A paired device's answer through the listener: the first one whose gate
/// and handler accept it.
async fn device_answer(
    phone: &device::Phone,
    repo: &str,
    revision: &str,
    help: &str,
) -> Result<v1::CreateCommentResponse, Status> {
    phone
        .call(
            "/reef.api.v1.CommentService/CreateComment",
            &CreateCommentRequest {
                repo: repo.to_owned(),
                revision: revision.to_owned(),
                kind: CommentKind::Instruction.into(),
                text: "Use 10.".to_owned(),
                reply_to: help.to_owned(),
                ..CreateCommentRequest::default()
            },
        )
        .await
}

// Test 22 (part B): a paired phone verified within its window answers the
// question, which is the go-ahead; its allow stays refused, a lapsed device
// is refused before anything is written, and a write token's answer still
// unblocks nothing.
#[tokio::test(flavor = "multi_thread")]
#[allow(
    clippy::too_many_lines,
    reason = "one escalation, then each answer to it"
)]
async fn intent_a_verified_devices_answer_lets_the_resolver_go_on() {
    let (daemon, repo) = fixture_with("[conflicts]\ntier = \"land\"\n", |config| {
        config.remote_limits.device_verification = Duration::from_millis(800);
    })
    .await;
    let client = &daemon.client;
    let s = scene(&daemon, &repo, "conflict.txt").await;
    let open = the_one(client, &repo.id).await;
    let response = escalate(client, &repo.id, &s.b, &open.id).await;
    let asked = response.comment.clone().unwrap();
    let addr = device::listening(&daemon).await;
    let mut face_id = Authenticator::new(Algorithm::Es256);
    let phone = device::verified_phone(client, addr, "iphone", &mut face_id).await;

    // The device's answer is the go-ahead: the same resolver, as the same
    // attempt, with the device's identity and token recorded.
    let answered = device_answer(&phone, &repo.id, &open.commit_id, &asked.id)
        .await
        .unwrap();
    let row = answered.assignment.as_ref().expect("the go-ahead");
    assert_eq!(
        (row.state(), row.reason()),
        (State::Assigned, Reason::Allowed)
    );
    assert_eq!(row.owner.as_ref().unwrap().workspace_id, s.b.id);
    assert_eq!(row.attempts, 1, "the same resolver is the same attempt");
    let escalation = row.escalation.as_ref().unwrap();
    assert_eq!(escalation.answer_id, answered.comment.as_ref().unwrap().id);
    let events = events_of(client, &repo.id, &open.id).await;
    let go_ahead = events.last().expect("the go-ahead's event");
    assert_eq!(
        (go_ahead.by_actor(), go_ahead.by_remote_token.as_str()),
        (TransitionActor::Human, phone.token_id.as_str())
    );
    let device_identity = daemon
        .handle
        .state()
        .db
        .remote_tokens()
        .unwrap()
        .into_iter()
        .find(|token| token.id == phone.token_id)
        .and_then(|token| token.identity_id)
        .expect("the device's token is linked to its person");
    assert_eq!(row.go_ahead_identity_id, device_identity);
    assert_eq!(go_ahead.by_identity_id, device_identity);

    // The same device's allow is refused, and moves nothing: R3.40's gate
    // refuses a device any AssignConflict.
    let refused = phone
        .call::<_, v1::AssignConflictResponse>(
            "/reef.api.v1.ConflictService/AssignConflict",
            &AssignConflictRequest {
                repo: repo.id.clone(),
                assignment: open.id.clone(),
                target: Some(v1::assign_conflict_request::Target::Allow(true)),
                actor: TransitionActor::Human.into(),
                ..AssignConflictRequest::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(
        status_reason(&refused),
        reef_api::error::REMOTE_ACCESS_DENIED
    );
    let after = the_one(client, &repo.id).await;
    assert_eq!(
        (after.state(), after.reason()),
        (State::Assigned, Reason::Allowed)
    );

    // A write token's allow is the handler's refusal, still.
    let remote = writer(&daemon, "alice").await;
    let refused = remote
        .assign_conflict(AssignConflictRequest {
            repo: repo.id.clone(),
            assignment: open.id.clone(),
            target: Some(v1::assign_conflict_request::Target::Allow(true)),
            actor: TransitionActor::Human.into(),
            ..AssignConflictRequest::default()
        })
        .await
        .unwrap_err();
    assert_eq!(refused.reason(), reef_api::error::REMOTE_HUMAN_REQUIRED);

    // Past the verification's window the gate refuses the answer before
    // anything is written, and the conflict stays blocked.
    tokio::time::sleep(Duration::from_millis(900)).await;
    let again = escalate(client, &repo.id, &s.b, &open.id).await;
    let second = again.comment.clone().unwrap();
    assert_eq!(
        (
            again.assignment.as_ref().unwrap().state(),
            again.assignment.as_ref().unwrap().reason()
        ),
        (State::Blocked, Reason::Intent)
    );
    let refused = device_answer(&phone, &repo.id, &open.commit_id, &second.id)
        .await
        .unwrap_err();
    assert_eq!(
        status_reason(&refused),
        reef_api::error::DEVICE_VERIFICATION_REQUIRED
    );
    let still = the_one(client, &repo.id).await;
    assert_eq!(
        (still.state(), still.reason()),
        (State::Blocked, Reason::Intent)
    );
    assert_eq!(
        help_of(client, &repo.id, &second.id).await.state(),
        HelpState::Open
    );

    // Test 11 still holds: a linked write token's answer is no go-ahead.
    let answered = remote
        .create_comment(CreateCommentRequest {
            repo: repo.id.clone(),
            revision: open.commit_id.clone(),
            kind: CommentKind::Instruction.into(),
            text: "Use 10.".to_owned(),
            reply_to: second.id.clone(),
            ..CreateCommentRequest::default()
        })
        .await
        .unwrap();
    assert!(answered.assignment.is_none(), "an unpaired token's answer");
    let still = the_one(client, &repo.id).await;
    assert_eq!(
        (still.state(), still.reason()),
        (State::Blocked, Reason::Intent)
    );
    daemon.stop().await;
}
