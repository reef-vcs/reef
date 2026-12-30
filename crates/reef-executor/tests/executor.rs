//! The reference executor against a real daemon (R3.06, ADR 0060; tests 4
//! to 8, 11 and 12 of the brief): materialization and its checks, a job
//! end to end over the socket and the remote listener, budgets, timeouts,
//! cancellation, shutdown, secrets and concurrency; and behavioral diffs
//! (R3.22, tests 27 to 29 of its brief).
//!
//! Checks run in this platform's sandbox when it applies here, and as
//! plain processes otherwise (a Seatbelt runner already inside a sandbox);
//! `REEF_EXECUTOR_TESTS_REQUIRE_SANDBOX=1` makes that a failure.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stderr,
    reason = "test helpers outside #[test] fns; a panic is the failure report, and a skip is said"
)]

use std::fmt::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reef_api::v1::{
    self, CreateIdentityRequest, CreateWorkspaceRequest, EditFilesRequest, FileEdit, IdentityKind,
    JobOutcome, JobState, ListEvidenceRequest, RemoteScope, SubmitJobRequest, TestOutcome,
    Workspace, edit_files_request, file_edit, submit_job_request,
};
use reef_daemon::client::Client;
use reef_daemon::client::remote::{RemoteTarget, RemoteUrl, Token};
use reef_daemon::config::Config as DaemonConfig;
use reef_daemon::testing::{
    SyntheticRepo, TestBackend, TestDaemon, no_automatic_snapshots, test_settings,
};
use reef_executor::config::{Config, SandboxKind, SandboxSection};
use reef_executor::job::{Context, Hidden};
use reef_executor::materialize::{self, BlobCache, MaterializeError};
use reef_executor::report::JobReport;
use reef_executor::sandbox::Backend;
use reef_executor::serve::{self, Options};
use reef_objects::{EntryValue, GitMode, Object, ObjectId};
use reef_testing::synth::Preset;
use tokio::sync::watch;

const OWNER: &str = "tester@host";

async fn fixture_with(configure: impl FnOnce(&mut DaemonConfig)) -> (TestDaemon, SyntheticRepo) {
    let (daemon, repo) = TestDaemon::with_synthetic_repo_and(Preset::Small, |config| {
        no_automatic_snapshots(config);
        config.file.history.enabled = false;
        configure(config);
    })
    .await;
    daemon.handle.state().manager.scheduler().pause_watcher();
    (daemon, repo)
}

async fn create(client: &Client, repo: &str) -> Workspace {
    client
        .create_workspace(CreateWorkspaceRequest {
            repo: repo.to_owned(),
            owner: OWNER.to_owned(),
            ..CreateWorkspaceRequest::default()
        })
        .await
        .unwrap()
        .workspace
        .unwrap()
}

fn write(ws: &Workspace, path: &str, content: &[u8]) {
    let path = Path::new(&ws.path).join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

async fn submit(client: &Client, ws: &Workspace, kinds: &[&str], targets: &[&str]) -> v1::Job {
    submit_with(client, ws, kinds, targets, None).await
}

async fn submit_with(
    client: &Client,
    ws: &Workspace,
    kinds: &[&str],
    targets: &[&str],
    wall: Option<Duration>,
) -> v1::Job {
    client
        .submit_job(SubmitJobRequest {
            workspace: ws.id.clone(),
            source: Some(submit_job_request::Source::Revision("@".to_owned())),
            kinds: kinds.iter().map(|k| (*k).to_owned()).collect(),
            targets: targets.iter().map(|t| (*t).to_owned()).collect(),
            budget: wall.map(|w| v1::Budget {
                wall_time: Some(prost_types::Duration {
                    seconds: i64::try_from(w.as_secs()).unwrap(),
                    nanos: 0,
                }),
                cpu_time: None,
            }),
            duplicate: true,
            ..SubmitJobRequest::default()
        })
        .await
        .unwrap()
        .job
        .unwrap()
}

/// An object's annotations, from its envelope.
async fn annotations(client: &Client, repo: &str, object: &v1::Evidence) -> serde_json::Value {
    let full = client
        .get_evidence(repo, &object.evidence_id)
        .await
        .unwrap()
        .evidence
        .unwrap();
    let envelope: reef_evidence::Envelope = serde_json::from_slice(&full.envelope).unwrap();
    let statement: serde_json::Value =
        serde_json::from_slice(&envelope.payload_bytes().unwrap()).unwrap();
    statement["predicate"]["annotations"].clone()
}

async fn get(client: &Client, id: &str) -> v1::Job {
    client
        .get_job(v1::GetJobRequest {
            job_id: id.to_owned(),
            ..v1::GetJobRequest::default()
        })
        .await
        .unwrap()
        .job
        .unwrap()
}

/// This platform's sandbox if it applies here; `None` (checks run
/// unsandboxed) otherwise, unless the environment requires it.
fn sandbox() -> Option<Backend> {
    let backend = Backend::resolve(&SandboxSection::default()).ok();
    let reason = match &backend {
        Some(backend) => match backend.self_test() {
            Ok(()) => return Some(backend.clone()),
            Err(error) => error.to_string(),
        },
        None => "no sandbox for this platform".to_owned(),
    };
    assert!(
        std::env::var_os("REEF_EXECUTOR_TESTS_REQUIRE_SANDBOX").is_none(),
        "REEF_EXECUTOR_TESTS_REQUIRE_SANDBOX is set and the sandbox does not apply: {reason}"
    );
    eprintln!("running checks unsandboxed: {reason}");
    None
}

struct Executor {
    ctx: Arc<Context>,
    shutdown: Arc<watch::Sender<bool>>,
    work: tempfile::TempDir,
    reports: Arc<Mutex<Vec<JobReport>>>,
}

/// An executor with `config` (TOML), its work directory a fresh temporary
/// one, the daemon's state directory hidden from checks. It claims
/// `behavioral-diff` in any sandbox, so the diff's tests run on macOS too.
fn executor(daemon: &TestDaemon, client: Client, config: &str, keep_work: bool) -> Executor {
    executor_as(daemon, client, config, keep_work, true)
}

/// [`executor`], claiming `behavioral-diff` in a sandbox that cannot
/// contain a check's processes only when `uncontained_behavioral` says so.
fn executor_as(
    daemon: &TestDaemon,
    client: Client,
    config: &str,
    keep_work: bool,
    uncontained_behavioral: bool,
) -> Executor {
    let work = tempfile::tempdir().unwrap();
    let mut text = format!("[work]\ndir = {:?}\n", work.path().display().to_string());
    let backend = sandbox();
    if backend.is_none() {
        text.push_str("[sandbox]\nkind = \"none\"\n");
    }
    text.push_str(config);
    let config = Config::parse(&text, None).unwrap();
    let backend = backend.unwrap_or(Backend::None);
    if backend == Backend::None {
        assert_eq!(config.sandbox.kind, SandboxKind::None);
    }
    serve::take_work_dir(&config.work_dir)
        .map(std::mem::forget)
        .unwrap();
    let cache =
        BlobCache::new(config.work_dir.join("blobs"), config.materialize.cache_size).unwrap();
    let (tx, rx) = watch::channel(false);
    let shutdown = Arc::new(tx);
    let name = config.name();
    let ctx = Arc::new(Context {
        client,
        config: Arc::new(config),
        backend,
        cache,
        hidden: Hidden {
            homes: reef_executor::config::home_dirs(),
            denied: vec![daemon.tmp.path().join("state")],
        },
        name,
        keep_work,
        shutdown: rx,
        stop: Arc::clone(&shutdown),
        claim_uncontained_behavioral_diffs: uncontained_behavioral,
    });
    Executor {
        ctx,
        shutdown,
        work,
        reports: Arc::new(Mutex::new(Vec::new())),
    }
}

impl Executor {
    /// Claims one job (waiting `wait`) and runs it.
    async fn once(&self, wait: Duration) -> Option<JobReport> {
        self.serve(Options {
            repos: Vec::new(),
            jobs: 1,
            once: true,
            wait,
            exit_when_idle: None,
        })
        .await;
        self.reports.lock().unwrap().pop()
    }

    async fn serve(&self, options: Options) {
        let reports = Arc::clone(&self.reports);
        serve::serve(
            Arc::clone(&self.ctx),
            options,
            Arc::new(move |report: &JobReport| reports.lock().unwrap().push(report.clone())),
        )
        .await
        .unwrap();
    }

    fn jobs_left(&self) -> usize {
        std::fs::read_dir(self.work.path().join("jobs"))
            .unwrap()
            .count()
    }
}

const CHECKS: &str = r#"
[[check]]
name = "exit"
kind = "test"
targets = ["*"]
run_target = ["sh", "-c", "echo running $REEF_CHECK_TARGET; exit \"$1\"", "sh", "{target}"]
error_exit = [75]

[[check]]
name = "fmt"
kind = "lint"
run = ["sh", "-c", "exit 0"]

[[check]]
name = "clippy"
kind = "lint"
run = ["sh", "-c", "echo clippy says no; exit 1"]
artifacts = ["report.txt"]
"#;

// 4
#[expect(clippy::too_many_lines, reason = "a tree, then each check in turn")]
#[tokio::test(flavor = "multi_thread")]
async fn materialize_checks_the_tree() {
    let (daemon, repo) = fixture_with(|_| {}).await;
    let client = &daemon.client;
    let ws = create(client, &repo.id).await;
    write(&ws, "plain.txt", b"hello\n");
    write(&ws, "nested/deep/file.rs", b"fn main() {}\n");
    write(&ws, "empty", b"");
    // Over jj's 1 MiB limit for a new file: tracked small first.
    write(&ws, "big.bin", b"small");
    submit(client, &ws, &["warm"], &[]).await;
    let big: Vec<u8> = (0..3 * 1024 * 1024u32)
        .map(|i| u8::try_from(i % 251).unwrap())
        .collect();
    write(&ws, "big.bin", &big);
    write(&ws, "run.sh", b"#!/bin/sh\necho hi\n");
    std::fs::set_permissions(
        Path::new(&ws.path).join("run.sh"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    std::os::unix::fs::symlink("plain.txt", Path::new(&ws.path).join("link")).unwrap();
    let job = submit(client, &ws, &["test"], &[]).await;
    let spec = job.spec.clone().unwrap();
    let work = tempfile::tempdir().unwrap();
    let cache = BlobCache::new(work.path().join("blobs"), 1 << 30).unwrap();
    let counted = Arc::new(Mutex::new(0u64));
    let seen = Arc::clone(&counted);
    let progress = move |_: u64, total: u64| *seen.lock().unwrap() = total;
    let tree = materialize::materialize(
        client,
        &repo.id,
        &spec,
        &work.path().join("one"),
        &cache,
        reef_executor::config::Verify::Disk,
        &progress,
    )
    .await
    .unwrap();
    assert!(tree.fetched > 5, "{tree:?}");
    let laid = work.path().join("one");
    assert_eq!(std::fs::read(laid.join("big.bin")).unwrap(), big);
    assert_eq!(
        std::fs::read_link(laid.join("link")).unwrap(),
        PathBuf::from("plain.txt")
    );
    let mode = std::os::unix::fs::PermissionsExt::mode(
        &std::fs::metadata(laid.join("run.sh"))
            .unwrap()
            .permissions(),
    );
    assert_eq!(mode & 0o777, 0o755);

    // One changed file: one blob read.
    write(&ws, "plain.txt", b"changed\n");
    let second = submit(client, &ws, &["test"], &[]).await;
    let tree = materialize::materialize(
        client,
        &repo.id,
        &second.spec.clone().unwrap(),
        &work.path().join("two"),
        &cache,
        reef_executor::config::Verify::Disk,
        &progress,
    )
    .await
    .unwrap();
    assert_eq!(tree.fetched, 1, "{tree:?}");
    assert_eq!(*counted.lock().unwrap(), 1);

    // A cache file changed after it was verified: the disk check fails.
    let blob_id =
        reef_objects::git::blob_id(reef_objects::git::GitHash::Sha1, &b"changed\n"[..]).unwrap();
    let hex = reef_objects::git::hex(&blob_id);
    let cached = work.path().join("blobs").join(&hex[..2]).join(&hex[2..]);
    std::fs::write(&cached, b"tampered\n").unwrap();
    let error = materialize::materialize(
        client,
        &repo.id,
        &second.spec.clone().unwrap(),
        &work.path().join("three"),
        &cache,
        reef_executor::config::Verify::Disk,
        &progress,
    )
    .await
    .unwrap_err();
    assert!(matches!(error, MaterializeError::Disk(_)), "{error}");

    // A tree id that is not the listing's: the listing step fails.
    let mut wrong = spec.clone();
    wrong.tree_id = "0".repeat(40);
    let error = materialize::materialize(
        client,
        &repo.id,
        &wrong,
        &work.path().join("four"),
        &cache,
        reef_executor::config::Verify::Disk,
        &progress,
    )
    .await
    .unwrap_err();
    assert!(matches!(error, MaterializeError::Listing(_)), "{error}");

    // A job by tree alone: no commit to read.
    let mut by_tree = spec.clone();
    by_tree.commit_id.clear();
    let error = materialize::materialize(
        client,
        &repo.id,
        &by_tree,
        &work.path().join("five"),
        &cache,
        reef_executor::config::Verify::Disk,
        &progress,
    )
    .await
    .unwrap_err();
    assert!(matches!(error, MaterializeError::NoCommit), "{error}");
    daemon.stop().await;
}

// 5
#[expect(clippy::too_many_lines, reason = "one job, then every check of it")]
#[tokio::test(flavor = "multi_thread")]
async fn a_job_end_to_end() {
    let (daemon, repo) = fixture_with(|_| {}).await;
    let client = &daemon.client;
    let ws = create(client, &repo.id).await;
    write(&ws, "reef-checks.toml", CHECKS.as_bytes());
    let exec = executor(&daemon, client.clone(), "", false);

    let job = submit(client, &ws, &["test"], &["0", "1", "75"]).await;
    let mut presence = client
        .subscribe_presence(v1::SubscribePresenceRequest {
            repos: vec![repo.id.clone()],
            kinds: vec![v1::PresenceKind::Job.into()],
            ..v1::SubscribePresenceRequest::default()
        })
        .await
        .unwrap();
    let report = exec.once(Duration::from_secs(5)).await.unwrap();
    // Every heartbeat was accepted: the phases a subscriber saw include
    // each pair's (an update the daemon refuses stops the executor).
    let mut phases = Vec::new();
    while let Ok(Some(Ok(frame))) =
        tokio::time::timeout(Duration::from_millis(500), presence.message())
            .await
            .map(Result::transpose)
    {
        for event in frame.events {
            if let Some(progress) = event.presence.and_then(|p| p.job).and_then(|j| j.progress) {
                phases.push(progress.phase);
            }
        }
    }
    assert!(
        phases.contains(&"materialize".to_owned()) || phases.iter().any(|p| p.starts_with("test:")),
        "{phases:?}"
    );
    assert_eq!(report.job_id, job.job_id);
    assert_eq!(report.outcome, "done", "{report:?}");
    assert_eq!(
        (report.pass, report.fail, report.error),
        (1, 1, 1),
        "{report:?}"
    );
    let read = get(client, &job.job_id).await;
    assert_eq!(read.state(), JobState::Completed);
    assert_eq!(read.outcome(), JobOutcome::Done);
    let result = |target: &str| {
        read.coverage
            .iter()
            .find(|c| c.target == target)
            .unwrap()
            .result()
    };
    assert_eq!(result("0"), v1::EvidenceResult::Pass);
    assert_eq!(result("1"), v1::EvidenceResult::Fail);
    assert_eq!(result("75"), v1::EvidenceResult::Error);

    let evidence = client
        .list_evidence(
            ListEvidenceRequest {
                repo: repo.id.clone(),
                job_id: job.job_id.clone(),
                ..ListEvidenceRequest::default()
            },
            0,
        )
        .await
        .unwrap()
        .items;
    assert_eq!(evidence.len(), 3);
    let sessions: std::collections::BTreeSet<String> = evidence
        .iter()
        .map(|e| {
            let identity = e.identity.as_ref().unwrap();
            assert_eq!(identity.status(), v1::IdentityStatus::Bound);
            let key = identity.key.as_ref().unwrap();
            assert_eq!(key.actor(), v1::SessionActor::Executor);
            key.session_id.clone()
        })
        .collect();
    assert_eq!(sessions.len(), 1, "one session for the job");
    for object in &evidence {
        assert_eq!(object.artifacts.len(), 1);
        assert_eq!(object.artifacts[0].state(), v1::ArtifactState::Stored);
        let annotations = annotations(client, &repo.id, object).await;
        assert_eq!(annotations["sandbox"]["kind"], exec.ctx.backend.kind());
        assert_eq!(annotations["verify"], "disk");
        assert_eq!(annotations["checks"][0]["source"], "repository");
        assert_eq!(
            annotations["checks"][0]["declaration"]
                .as_str()
                .unwrap()
                .len(),
            64
        );
        assert_eq!(annotations["repository_checks"].as_str().unwrap().len(), 64);
    }
    assert_eq!(exec.jobs_left(), 0, "the job's directory is removed");

    // The whole lint: two checks, one failing, with finer objects; the
    // declared artifact is missing, which the note says.
    let lint = submit(client, &ws, &["lint"], &[]).await;
    let report = exec.once(Duration::from_secs(5)).await.unwrap();
    assert_eq!(report.outcome, "done", "{report:?}");
    assert_eq!(report.fail, 1);
    let objects = client
        .list_evidence(
            ListEvidenceRequest {
                repo: repo.id.clone(),
                job_id: lint.job_id.clone(),
                ..ListEvidenceRequest::default()
            },
            0,
        )
        .await
        .unwrap()
        .items;
    let targets: std::collections::BTreeSet<&str> =
        objects.iter().map(|e| e.target.as_str()).collect();
    assert_eq!(targets, ["", "#clippy", "#fmt"].into_iter().collect());
    let summary = objects.iter().find(|e| e.target.is_empty()).unwrap();
    assert_eq!(summary.result(), v1::EvidenceResult::Fail);
    let annotations = annotations(client, &repo.id, summary).await;
    assert!(
        annotations["note"].as_str().unwrap().contains("report.txt"),
        "{annotations}"
    );

    // A kind nothing declares: an error with a note, and still DONE.
    let build = submit(client, &ws, &["build"], &[]).await;
    let report = exec.once(Duration::from_secs(5)).await.unwrap();
    assert_eq!(report.outcome, "done");
    assert_eq!(report.error, 1);
    assert!(
        report.pairs[0]
            .note
            .as_deref()
            .unwrap()
            .contains("no check")
    );
    assert_eq!(get(client, &build.job_id).await.outcome(), JobOutcome::Done);

    // A job by tree alone completes FAILED.
    let spec = job.spec.clone().unwrap();
    let by_tree = client
        .submit_job(SubmitJobRequest {
            repo: repo.id.clone(),
            source: Some(submit_job_request::Source::TreeId(spec.tree_id)),
            kinds: vec!["test".into()],
            ..SubmitJobRequest::default()
        })
        .await
        .unwrap()
        .job
        .unwrap();
    let report = exec.once(Duration::from_secs(5)).await.unwrap();
    assert_eq!(report.outcome, "failed");
    assert!(report.message.unwrap().contains("no commit"));
    let read = get(client, &by_tree.job_id).await;
    assert_eq!(read.outcome(), JobOutcome::Failed);
    daemon.stop().await;
}

fn remote_on(config: &mut DaemonConfig) {
    config.file.remote.enabled = true;
    "127.0.0.1:0".clone_into(&mut config.file.remote.listen);
    config.file.remote.names = vec!["localhost".to_owned()];
}

async fn remote_client(daemon: &TestDaemon, identity: &str) -> (Client, String) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let addr = loop {
        if let Some(addr) = daemon.handle.state().remote.bound_addr() {
            break addr;
        }
        assert!(std::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let status = daemon.client.daemon_status(true).await.unwrap();
    let fingerprint = status.remote.unwrap().certificate.unwrap().fingerprint;
    let created = daemon
        .client
        .create_remote_token_for(
            "ci",
            RemoteScope::Write,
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
    (
        Client::connect_remote(&target).await.unwrap(),
        created.secret,
    )
}

// 6, 11
#[tokio::test(flavor = "multi_thread")]
async fn remote_with_a_ci_token_and_a_cache() {
    let (daemon, repo) = fixture_with(remote_on).await;
    let client = &daemon.client;
    client
        .create_identity(CreateIdentityRequest {
            name: "ci-main".into(),
            kind: IdentityKind::Ci.into(),
            ..CreateIdentityRequest::default()
        })
        .await
        .unwrap();
    let ws = create(client, &repo.id).await;
    // The tree declares a passing test; this executor denies it and runs
    // its own, which counts runs in its cache and prints its environment.
    write(
        &ws,
        "reef-checks.toml",
        b"[[check]]\nname = \"tree\"\nkind = \"test\"\nrun = [\"sh\", \"-c\", \"exit 0\"]\n",
    );
    let (remote, secret) = remote_client(&daemon, "ci-main").await;
    let config = r#"
[repository]
checks = "deny"

[[check]]
name = "cached"
kind = "test"
run = ["sh", "-c", "env; ls -a \"$HOME\"; if [ -f \"$REEF_CHECK_CACHE/seen\" ]; then exit 0; fi; touch \"$REEF_CHECK_CACHE/seen\"; exit 1"]
cache = true
"#;
    let exec = executor(&daemon, remote, config, true);
    let first = submit(client, &ws, &["test"], &[]).await;
    let report = exec.once(Duration::from_secs(5)).await.unwrap();
    assert_eq!(report.job_id, first.job_id);
    assert_eq!(report.fail, 1, "the first run has no cache: {report:?}");
    let second = submit(client, &ws, &["test"], &[]).await;
    let report = exec.once(Duration::from_secs(5)).await.unwrap();
    assert_eq!(report.job_id, second.job_id);
    assert_eq!(
        report.pass, 1,
        "the second sees the first's cache: {report:?}"
    );
    let objects = client
        .list_evidence(
            ListEvidenceRequest {
                repo: repo.id.clone(),
                job_id: second.job_id.clone(),
                ..ListEvidenceRequest::default()
            },
            0,
        )
        .await
        .unwrap()
        .items;
    assert_eq!(objects.len(), 1);
    let identity = objects[0].identity.as_ref().unwrap();
    assert_eq!(identity.status(), v1::IdentityStatus::Bound);
    assert_eq!(identity.key.as_ref().unwrap().identity, "ci-main");
    let annotations = annotations(client, &repo.id, &objects[0]).await;
    assert_eq!(annotations["checks"][0]["source"], "executor");
    assert_eq!(annotations["checks"][0]["cache"], true);
    assert!(annotations.get("repository_checks").is_none());

    // 11: no secret in anything the check wrote, or its log.
    let mut scanned = 0;
    for entry in walk(exec.work.path()) {
        let Ok(bytes) = std::fs::read(&entry) else {
            continue;
        };
        scanned += 1;
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains(&secret),
            "the remote token in {}",
            entry.display()
        );
        assert!(
            !text.contains("PRIVATE KEY"),
            "a private key in {}",
            entry.display()
        );
        assert!(
            !text.contains("REEF_REMOTE"),
            "a remote variable in {}",
            entry.display()
        );
    }
    assert!(scanned > 2, "the kept job directories were scanned");
    daemon.stop().await;
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_owned()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => stack.push(path),
                Ok(kind) if kind.is_file() => out.push(path),
                _ => {}
            }
        }
    }
    out
}

// 7
#[tokio::test(flavor = "multi_thread")]
async fn budgets_and_timeouts() {
    let (daemon, repo) = fixture_with(|_| {}).await;
    let client = &daemon.client;
    let ws = create(client, &repo.id).await;
    let config = r#"
[repository]
checks = "deny"

[run]
kill_grace = "1s"

[[check]]
name = "slow"
kind = "test"
timeout = "1s"
run = ["sh", "-c", "sleep 30"]

[[check]]
name = "slower"
kind = "lint"
run = ["sh", "-c", "sleep 600"]
"#;
    let exec = executor(&daemon, client.clone(), config, false);
    // A check past its own timeout: error, stopped by timeout, and the job
    // goes on to DONE.
    submit(client, &ws, &["test"], &[]).await;
    let report = exec.once(Duration::from_secs(5)).await.unwrap();
    assert_eq!(report.outcome, "done", "{report:?}");
    assert_eq!(report.error, 1);
    // A check past the job's wall time: the job is BUDGET_EXHAUSTED. The wall
    // time runs from the claim, so a slow enough machine uses it up before the
    // first check starts, or for so long that the daemon, which expires a job
    // 60 seconds after its wall time, takes it back (`lost`). Neither run
    // shows what happens to a check, so the job gets twice as long.
    let mut wall = Duration::from_secs(10);
    let (job, report) = loop {
        let job = submit_with(client, &ws, &["lint", "test"], &[], Some(wall)).await;
        let report = exec.once(Duration::from_secs(5)).await.unwrap();
        if report.outcome != "lost" {
            assert_eq!(report.outcome, "budget_exhausted", "{report:?}");
            if report.pairs[0].result.is_some() {
                break (job, report);
            }
            assert_eq!(
                report.message.as_deref(),
                Some("wall time ran out after 0 of 2 pairs")
            );
        }
        wall *= 2;
        assert!(wall <= Duration::from_secs(320), "too slow: {report:?}");
    };
    assert_eq!(
        report.pairs[0].result.as_deref(),
        Some("error"),
        "{report:?}"
    );
    assert_eq!(report.pairs[1].result, None, "the second pair never ran");
    let read = get(client, &job.job_id).await;
    assert_eq!(read.outcome(), JobOutcome::BudgetExhausted);
    let objects = client
        .list_evidence(
            ListEvidenceRequest {
                repo: repo.id.clone(),
                job_id: job.job_id.clone(),
                ..ListEvidenceRequest::default()
            },
            0,
        )
        .await
        .unwrap()
        .items;
    let annotations = annotations(client, &repo.id, &objects[0]).await;
    assert_eq!(annotations["checks"][0]["stopped"], "budget");
    // Killed, not waited for.
    let ran = annotations["checks"][0]["wall_ms"].as_u64().unwrap();
    assert!(ran < 600_000, "{ran} ms");
    daemon.stop().await;
}

// 8
#[tokio::test(flavor = "multi_thread")]
async fn cancel_and_shutdown() {
    let (daemon, repo) = fixture_with(|_| {}).await;
    let client = &daemon.client;
    let ws = create(client, &repo.id).await;
    let config = r#"
[executor]
lease = "15s"

[repository]
checks = "deny"

[run]
kill_grace = "1s"

[[check]]
name = "slow"
kind = "test"
run = ["sh", "-c", "sleep 60"]
"#;
    let exec = executor(&daemon, client.clone(), config, false);
    // Cancelled mid-check: the next heartbeat finds it, the check is
    // killed, nothing more is sent.
    let job = submit(client, &ws, &["test"], &[]).await;
    let running = {
        let ctx = Arc::clone(&exec.ctx);
        let reports = Arc::clone(&exec.reports);
        tokio::spawn(async move {
            serve::serve(
                ctx,
                Options {
                    repos: Vec::new(),
                    jobs: 1,
                    once: true,
                    wait: Duration::from_secs(5),
                    exit_when_idle: None,
                },
                Arc::new(move |r: &JobReport| reports.lock().unwrap().push(r.clone())),
            )
            .await
        })
    };
    wait_for(client, &job.job_id, |j| {
        j.progress.as_ref().is_some_and(|p| p.phase == "test")
    })
    .await;
    client
        .cancel_job(v1::CancelJobRequest {
            job_id: job.job_id.clone(),
            reason: "superseded".into(),
            ..v1::CancelJobRequest::default()
        })
        .await
        .unwrap();
    let started = std::time::Instant::now();
    running.await.unwrap().unwrap();
    // The next heartbeat (a third of the 15 s lease) finds it, and the
    // 60 s check is killed: well under the check's own length, with room
    // for a loaded runner.
    assert!(
        started.elapsed() < Duration::from_secs(25),
        "{:?}",
        started.elapsed()
    );
    let report = exec.reports.lock().unwrap().pop().unwrap();
    assert_eq!(report.outcome, "lost", "{report:?}");
    assert_eq!(get(client, &job.job_id).await.evidence_count, 0);

    // Shutdown mid-check: the job is released, back in the queue.
    let job = submit(client, &ws, &["test"], &[]).await;
    let running = {
        let ctx = Arc::clone(&exec.ctx);
        let reports = Arc::clone(&exec.reports);
        tokio::spawn(async move {
            serve::serve(
                ctx,
                Options {
                    repos: Vec::new(),
                    jobs: 1,
                    once: true,
                    wait: Duration::from_secs(5),
                    exit_when_idle: None,
                },
                Arc::new(move |r: &JobReport| reports.lock().unwrap().push(r.clone())),
            )
            .await
        })
    };
    wait_for(client, &job.job_id, |j| {
        j.progress.as_ref().is_some_and(|p| p.phase == "test")
    })
    .await;
    exec.shutdown.send(true).unwrap();
    running.await.unwrap().unwrap();
    let report = exec.reports.lock().unwrap().pop().unwrap();
    assert_eq!(report.outcome, "released", "{report:?}");
    assert_eq!(get(client, &job.job_id).await.state(), JobState::Queued);
    assert_eq!(exec.jobs_left(), 0);
    daemon.stop().await;
}

async fn wait_for(client: &Client, id: &str, done: impl Fn(&v1::Job) -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(90);
    loop {
        let job = get(client, id).await;
        if done(&job) {
            return;
        }
        assert!(std::time::Instant::now() < deadline, "{job:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

// 12
#[tokio::test(flavor = "multi_thread")]
async fn jobs_run_at_once() {
    let (daemon, repo) = fixture_with(|_| {}).await;
    let client = &daemon.client;
    let ws = create(client, &repo.id).await;
    let config = r#"
[repository]
checks = "deny"

[[check]]
name = "nap"
kind = "test"
run = ["sh", "-c", "sleep 4"]

[[check]]
name = "quick"
kind = "lint"
run = ["true"]
"#;
    let exec = executor(&daemon, client.clone(), config, false);
    // One job first, so the three below find the blobs cached.
    submit(client, &ws, &["lint"], &[]).await;
    assert_eq!(
        exec.once(Duration::from_secs(5)).await.unwrap().outcome,
        "done"
    );
    let mut ids = Vec::new();
    for _ in 0..3 {
        ids.push(submit(client, &ws, &["test"], &[]).await.job_id);
    }
    exec.serve(Options {
        repos: Vec::new(),
        jobs: 3,
        once: false,
        wait: Duration::ZERO,
        exit_when_idle: Some(Duration::from_secs(3)),
    })
    .await;
    let reports = exec.reports.lock().unwrap().clone();
    assert_eq!(reports.len(), 3, "{reports:?}");
    assert!(reports.iter().all(|r| r.outcome == "done" && r.pass == 1));
    // All three ran at once: the last claim came before the first finish
    // (one after another, each would finish before the next was claimed).
    // By the daemon's clock, not a wall-time bound a loaded runner misses.
    let mut claimed = Vec::new();
    let mut finished = Vec::new();
    for id in &ids {
        let job = get(client, id).await;
        claimed.push(job.claimed_at.unwrap());
        finished.push(job.finished_at.unwrap());
    }
    let at = |t: &prost_types::Timestamp| (t.seconds, t.nanos);
    let last_claim = claimed.iter().map(at).max().unwrap();
    let first_finish = finished.iter().map(at).min().unwrap();
    assert!(
        last_claim < first_finish,
        "claims {claimed:?}, finishes {finished:?}"
    );
    let mut sessions = std::collections::BTreeSet::new();
    for id in &ids {
        let objects = client
            .list_evidence(
                ListEvidenceRequest {
                    repo: repo.id.clone(),
                    job_id: id.clone(),
                    ..ListEvidenceRequest::default()
                },
                0,
            )
            .await
            .unwrap()
            .items;
        sessions.insert(
            objects[0]
                .identity
                .as_ref()
                .unwrap()
                .key
                .as_ref()
                .unwrap()
                .session_id
                .clone(),
        );
    }
    assert_eq!(sessions.len(), 3, "a session per job");
    daemon.stop().await;
}

fn median(mut samples: Vec<Duration>) -> Duration {
    samples.sort();
    samples[samples.len() / 2]
}

// Benchmarks for docs/benchmarks.md: the sandbox's start, a job's
// overhead, and materializing the small and medium presets cold and warm,
// over the socket and the remote listener. Release only.
#[expect(clippy::too_many_lines, reason = "one measurement after another")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "timings; run with --release --run-ignored"]
async fn timings() {
    use reef_executor::config::Verify;
    use reef_executor::sandbox::Policy;
    // The sandbox's start: `true` sandboxed, less `true` alone.
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let policy = Policy {
        cwd: cwd.clone(),
        writable: vec![cwd],
        hidden: reef_executor::config::home_dir().into_iter().collect(),
        env: vec![("PATH".into(), "/usr/bin:/bin".into())],
        ..Policy::default()
    };
    let truth = if Path::new("/usr/bin/true").exists() {
        "/usr/bin/true"
    } else {
        "/bin/true"
    };
    let time = |backend: &Backend| {
        median(
            (0..30)
                .map(|_| {
                    let started = std::time::Instant::now();
                    let status = backend
                        .command(&policy, &[truth.to_owned()])
                        .unwrap()
                        .status()
                        .unwrap();
                    assert!(status.success());
                    started.elapsed()
                })
                .collect(),
        )
    };
    if let Some(backend) = sandbox() {
        let plain = time(&Backend::None);
        let boxed = time(&backend);
        eprintln!(
            "TIMING sandbox start ({}): {:?} (plain {plain:?}, sandboxed {boxed:?})",
            backend.kind(),
            boxed.saturating_sub(plain)
        );
    }

    for preset in [Preset::Small, Preset::Medium] {
        let (daemon, repo) = TestDaemon::with_synthetic_repo_and(preset, |config| {
            no_automatic_snapshots(config);
            config.file.history.enabled = false;
            remote_on(config);
        })
        .await;
        let client = &daemon.client;
        let ws = create(client, &repo.id).await;
        let job = submit(client, &ws, &["test"], &[]).await;
        let spec = job.spec.clone().unwrap();
        let work = tempfile::tempdir().unwrap();
        let cache = BlobCache::new(work.path().join("blobs"), 8 << 30).unwrap();
        let none = |_: u64, _: u64| {};
        let mut n = 0;
        let mut materialize = |client: Client, spec: v1::JobSpec, verify: Verify| {
            n += 1;
            let into = work.path().join(format!("t{n}"));
            let cache = &cache;
            let repo = repo.id.clone();
            async move {
                let started = std::time::Instant::now();
                let tree =
                    materialize::materialize(&client, &repo, &spec, &into, cache, verify, &none)
                        .await
                        .unwrap();
                (started.elapsed(), tree)
            }
        };
        let (cold, tree) = materialize(client.clone(), spec.clone(), Verify::Disk).await;
        let (warm_listing, _) = materialize(client.clone(), spec.clone(), Verify::Listing).await;
        let (warm_disk, _) = materialize(client.clone(), spec.clone(), Verify::Disk).await;
        // One changed file.
        write(&ws, "changed.txt", b"changed\n");
        let changed = submit(client, &ws, &["test"], &[]).await.spec.unwrap();
        let (one, _) = materialize(client.clone(), changed, Verify::Disk).await;
        eprintln!(
            "TIMING materialize {preset:?} ({} entries, {} bytes): cold {cold:?}, warm {warm_disk:?} (listing only {warm_listing:?}, so the disk check {:?}), one changed file {one:?}",
            tree.entries,
            tree.fetched_bytes,
            warm_disk.saturating_sub(warm_listing)
        );
        if preset == Preset::Small {
            // Cold over the remote listener on loopback.
            client
                .create_identity(CreateIdentityRequest {
                    name: "ci-bench".into(),
                    kind: IdentityKind::Ci.into(),
                    ..CreateIdentityRequest::default()
                })
                .await
                .unwrap();
            let (remote, _) = remote_client(&daemon, "ci-bench").await;
            let remote_cache = BlobCache::new(work.path().join("remote-blobs"), 8 << 30).unwrap();
            let started = std::time::Instant::now();
            materialize::materialize(
                &remote,
                &repo.id,
                &spec,
                &work.path().join("remote"),
                &remote_cache,
                Verify::Disk,
                &none,
            )
            .await
            .unwrap();
            eprintln!(
                "TIMING remote materialize Small, cold: {:?}",
                started.elapsed()
            );

            // A job's overhead: one pair running `true`, warm cache, claim
            // to completion.
            let exec = executor(
                &daemon,
                client.clone(),
                "[repository]\nchecks = \"deny\"\n[[check]]\nname = \"t\"\nkind = \"test\"\nrun = [\"true\"]\n",
                false,
            );
            submit(client, &ws, &["test"], &[]).await;
            exec.once(Duration::from_secs(5)).await.unwrap();
            let mut samples = Vec::new();
            for _ in 0..7 {
                submit(client, &ws, &["test"], &[]).await;
                let report = exec.once(Duration::from_secs(5)).await.unwrap();
                assert_eq!(report.pass, 1);
                samples.push(Duration::from_millis(report.elapsed_ms));
            }
            eprintln!(
                "TIMING job overhead (one `true`, warm): {:?}",
                median(samples)
            );
        }
        daemon.stop().await;
    }
}

// 10: a real toolchain inside the sandbox: a crate with a build script and
// a test, built and tested offline with the default read paths and
// environment.
#[tokio::test(flavor = "multi_thread")]
async fn a_rust_crate_builds_in_the_sandbox() {
    let (daemon, repo) = fixture_with(|_| {}).await;
    let client = &daemon.client;
    let ws = create(client, &repo.id).await;
    write(
        &ws,
        "probe-crate/Cargo.toml",
        b"[package]\nname = \"probe-crate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    );
    write(
        &ws,
        "probe-crate/build.rs",
        b"fn main() { println!(\"cargo:rustc-env=PROBE_BUILT=yes\"); }\n",
    );
    write(
        &ws,
        "probe-crate/src/lib.rs",
        b"pub fn built() -> &'static str { env!(\"PROBE_BUILT\") }\n#[cfg(test)]\nmod tests { #[test] fn it_built() { assert_eq!(super::built(), \"yes\"); } }\n",
    );
    // The toolchain the test runs with: a runner whose rustup has no
    // default (CI's self-hosted Mac) names it only in RUSTUP_TOOLCHAIN,
    // which a check's environment, built from nothing, does not carry.
    // Else the channel this repository pins.
    let toolchain = std::env::var("RUSTUP_TOOLCHAIN")
        .ok()
        .or_else(|| {
            let pinned = std::fs::read_to_string(
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../../rust-toolchain.toml"),
            )
            .ok()?;
            let table: toml::Table = pinned.parse().ok()?;
            Some(table.get("toolchain")?.get("channel")?.as_str()?.to_owned())
        })
        .map(|t| format!("env = {{ RUSTUP_TOOLCHAIN = {t:?} }}\n"))
        .unwrap_or_default();
    write(
        &ws,
        "reef-checks.toml",
        format!(
            "[[check]]\nname = \"cargo\"\nkind = \"test\"\nrun = [\"cargo\", \"test\", \"--offline\", \"--manifest-path\", \"probe-crate/Cargo.toml\"]\ntimeout = \"10m\"\n{toolchain}"
        )
        .as_bytes(),
    );
    let exec = executor(&daemon, client.clone(), "", true);
    submit(client, &ws, &["test"], &[]).await;
    let report = exec.once(Duration::from_secs(5)).await.unwrap();
    let logs: Vec<PathBuf> = walk(exec.work.path())
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "log"))
        .collect();
    let log = logs
        .iter()
        .map(|p| std::fs::read_to_string(p).unwrap_or_default())
        .collect::<String>();
    assert_eq!(report.pass, 1, "{report:?}\n{log}");
    assert!(log.contains("test tests::it_built ... ok"), "{log}");
    daemon.stop().await;
}

// 7: CPU time is checked before each check; a pair cut short gets no
// summary, and the job is BUDGET_EXHAUSTED.
#[tokio::test(flavor = "multi_thread")]
async fn cpu_time_runs_out_between_checks() {
    let (daemon, repo) = fixture_with(|_| {}).await;
    let client = &daemon.client;
    let ws = create(client, &repo.id).await;
    let config = r#"
[repository]
checks = "deny"

[[check]]
name = "burn"
kind = "lint"
run = ["sh", "-c", "i=0; while [ $i -lt 3000000 ]; do i=$((i+1)); done"]

[[check]]
name = "after"
kind = "lint"
run = ["sh", "-c", "touch never-ran"]
"#;
    let exec = executor(&daemon, client.clone(), config, true);
    let job = client
        .submit_job(SubmitJobRequest {
            workspace: ws.id.clone(),
            source: Some(submit_job_request::Source::Revision("@".to_owned())),
            kinds: vec!["lint".into()],
            budget: Some(v1::Budget {
                wall_time: None,
                cpu_time: Some(prost_types::Duration {
                    seconds: 1,
                    nanos: 0,
                }),
            }),
            ..SubmitJobRequest::default()
        })
        .await
        .unwrap()
        .job
        .unwrap();
    let report = exec.once(Duration::from_secs(5)).await.unwrap();
    assert_eq!(report.outcome, "budget_exhausted", "{report:?}");
    assert!(report.cpu_ms >= 1000, "{report:?}");
    assert!(
        walk(exec.work.path())
            .iter()
            .all(|p| !p.ends_with("never-ran"))
    );
    assert_eq!(get(client, &job.job_id).await.evidence_count, 0);
    daemon.stop().await;
}

// S-86/S-83: a declared artifact behind a link, as a link, or not a
// regular file is refused, and never read from outside the tree.
#[tokio::test(flavor = "multi_thread")]
async fn artifacts_never_follow_links() {
    let (daemon, repo) = fixture_with(|_| {}).await;
    let client = &daemon.client;
    let ws = create(client, &repo.id).await;
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("secret"), "outside secret").unwrap();
    let target = outside.path().display().to_string();
    let config = format!(
        r#"
[repository]
checks = "deny"

[[check]]
name = "links"
kind = "lint"
run = ["sh", "-c", "ln -s {target}/secret file-link; ln -s {target} dir-link; mkfifo fifo; mkdir d; echo ok > d/real.txt"]
artifacts = ["file-link", "dir-link/secret", "fifo", "d/real.txt"]
"#
    );
    let exec = executor(&daemon, client.clone(), &config, false);
    let job = submit(client, &ws, &["lint"], &[]).await;
    let report = exec.once(Duration::from_secs(5)).await.unwrap();
    assert_eq!(report.pass, 1, "{report:?}");
    let objects = client
        .list_evidence(
            ListEvidenceRequest {
                repo: repo.id.clone(),
                job_id: job.job_id.clone(),
                ..ListEvidenceRequest::default()
            },
            0,
        )
        .await
        .unwrap()
        .items;
    // The log and d/real.txt; the three others refused with a note.
    assert_eq!(objects[0].artifacts.len(), 2, "{:?}", objects[0].artifacts);
    let names: Vec<&str> = objects[0]
        .artifacts
        .iter()
        .map(|a| a.name.as_str())
        .collect();
    assert!(names.contains(&"d/real.txt"), "{names:?}");
    let note = annotations(client, &repo.id, &objects[0]).await["note"].clone();
    let note = note.as_str().unwrap();
    for refused in ["file-link", "dir-link/secret", "fifo"] {
        assert!(note.contains(refused), "{note}");
    }
    daemon.stop().await;
}

// R3.42 test 12: an executor with `keyless = true` signs a job's evidence
// with keys Fulcio certified (the fake on loopback), had when the job first
// signs and renewed in one session when less than three minutes remain.
#[tokio::test(flavor = "multi_thread")]
async fn a_keyless_job() {
    use reef_testing::sigstore::San;
    use reef_testing::sigstore::fake::FakeSigstore;
    const ISSUER: &str = "https://token.actions.githubusercontent.com";
    const SUBJECT: &str = "https://github.com/o/r/.github/workflows/reef.yml@refs/heads/main";
    let fake = FakeSigstore::start(ISSUER, San::Uri(SUBJECT.to_owned()));
    // Leaves that end within three minutes: every pair renews its key.
    fake.set_lifetime(150);
    let root_dir = tempfile::tempdir().unwrap();
    let root = root_dir.path().join("trusted_root.json");
    std::fs::write(&root, fake.trusted_root()).unwrap();
    let (daemon, repo) = fixture_with(|config| {
        config.file.sigstore.trusted_root = root.display().to_string();
    })
    .await;
    let client = &daemon.client;
    client
        .create_identity(CreateIdentityRequest {
            name: "ci-main".into(),
            kind: IdentityKind::Ci.into(),
            oidc: vec![v1::OidcMatchSpec {
                issuer: ISSUER.into(),
                subject: SUBJECT.into(),
            }],
            ..CreateIdentityRequest::default()
        })
        .await
        .unwrap();
    // The executor reads its token and endpoints from its environment, as
    // in CI. Each test runs in its own process under nextest.
    #[allow(
        unsafe_code,
        reason = "this test's own process sets its environment before any thread reads it"
    )]
    // SAFETY: the variables are set before the executor starts, and nothing
    // else in this process reads or writes them concurrently.
    unsafe {
        std::env::set_var("SIGSTORE_ID_TOKEN", fake.token());
        std::env::set_var("REEF_SIGSTORE_FULCIO_URL", fake.url());
        std::env::set_var("REEF_SIGSTORE_REKOR_URL", fake.url());
    }
    let ws = create(client, &repo.id).await;
    write(&ws, "reef-checks.toml", CHECKS.as_bytes());
    let exec = executor(
        &daemon,
        client.clone(),
        "[executor]\nkeyless = true\n",
        false,
    );
    let job = submit(client, &ws, &["test"], &["0", "1"]).await;
    let report = exec.once(Duration::from_secs(5)).await.unwrap();
    assert_eq!(report.outcome, "done", "{report:?}");
    let evidence = client
        .list_evidence(
            ListEvidenceRequest {
                repo: repo.id.clone(),
                job_id: job.job_id.clone(),
                ..ListEvidenceRequest::default()
            },
            0,
        )
        .await
        .unwrap()
        .items;
    assert_eq!(evidence.len(), 2);
    let mut sessions = std::collections::BTreeSet::new();
    let mut keys = std::collections::BTreeSet::new();
    for object in &evidence {
        let identity = object.identity.as_ref().unwrap();
        assert_eq!(identity.status(), v1::IdentityStatus::Bound);
        let key = identity.key.as_ref().unwrap();
        assert_eq!(key.issuer_kind(), v1::IssuerKind::Sigstore);
        assert_eq!(key.identity, "ci-main");
        assert_eq!(key.actor(), v1::SessionActor::Executor);
        assert_eq!(key.sigstore.as_ref().unwrap().oidc_subject, SUBJECT);
        sessions.insert(key.session_id.clone());
        keys.insert(key.key_id.clone());
    }
    assert_eq!(sessions.len(), 1, "one session for the job");
    assert_eq!(keys.len(), 2, "a renewed key per pair");
    // A keyless executor names no identity.
    let error =
        Config::parse("[executor]\nkeyless = true\nidentity = \"ci-main\"\n", None).unwrap_err();
    assert!(error.to_string().contains("keyless"), "{error}");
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

/// The test check every behavioral test declares: it writes its report
/// from the tree's `results.xml`, and exits 0 with no report when there is
/// none.
const SUITE: &str = r#"
[[check]]
name = "suite"
kind = "test"
run = ["sh", "-c", "cp results.xml report.xml || true"]
report = { format = "junit", path = "report.xml" }
"#;

/// A `JUnit` report of `cases`, each `(name, "pass" | "fail")`.
fn junit(cases: &[(&str, &str)]) -> String {
    let cases: String = cases
        .iter()
        .map(|(name, state)| match *state {
            "fail" => {
                format!("<testcase classname=\"suite\" name=\"{name}\"><failure/></testcase>")
            }
            _ => format!("<testcase classname=\"suite\" name=\"{name}\"/>"),
        })
        .collect();
    format!("<testsuites><testsuite name=\"suite\">{cases}</testsuite></testsuites>")
}

/// A `behavioral-diff` job on `commit`, against its parent.
async fn behavioral(client: &Client, repo: &str, commit: &str, targets: &[&str]) -> v1::Job {
    client
        .submit_job(SubmitJobRequest {
            repo: repo.to_owned(),
            source: Some(submit_job_request::Source::Revision(commit.to_owned())),
            kinds: vec![reef_evidence::BEHAVIORAL_DIFF.to_owned()],
            targets: targets.iter().map(|t| (*t).to_owned()).collect(),
            duplicate: true,
            ..SubmitJobRequest::default()
        })
        .await
        .unwrap()
        .job
        .unwrap()
}

/// A job's objects, by target.
async fn objects_of(client: &Client, repo: &str, job: &str) -> Vec<v1::Evidence> {
    let mut objects = client
        .list_evidence(
            ListEvidenceRequest {
                repo: repo.to_owned(),
                job_id: job.to_owned(),
                ..ListEvidenceRequest::default()
            },
            0,
        )
        .await
        .unwrap()
        .items;
    objects.sort_by(|a, b| a.target.cmp(&b.target));
    objects
}

/// An artifact's bytes.
async fn artifact_bytes(client: &Client, repo: &str, sha256: &str) -> Vec<u8> {
    let mut stream = client.read_artifact(repo, sha256, 0, 0).await.unwrap();
    let mut bytes = Vec::new();
    while let Some(message) = stream.message().await.unwrap() {
        bytes.extend(message.data);
    }
    bytes
}

fn changes(behavior: &v1::EvidenceBehavior) -> Vec<(String, TestOutcome, TestOutcome)> {
    behavior
        .changes
        .iter()
        .map(|c| (c.test.clone(), c.before(), c.after()))
        .collect()
}

// R3.22 27
#[expect(
    clippy::too_many_lines,
    reason = "a diff, then the same base from the cache"
)]
#[tokio::test(flavor = "multi_thread")]
async fn a_behavioral_diff_end_to_end() {
    use TestOutcome::{Absent, Fail, Pass};
    let (daemon, repo) = fixture_with(|_| {}).await;
    let client = &daemon.client;
    let base = commit_on(
        client,
        &repo.id,
        "root()",
        &[
            ("reef-checks.toml", SUITE),
            (
                "results.xml",
                &junit(&[("a", "pass"), ("b", "pass"), ("c", "pass")]),
            ),
        ],
    )
    .await;
    let after = junit(&[("a", "pass"), ("b", "fail"), ("d", "pass")]);
    let child = commit_on(
        client,
        &repo.id,
        &base.commit_id,
        &[("results.xml", &after)],
    )
    .await;
    let exec = executor(&daemon, client.clone(), "", false);
    let job = behavioral(client, &repo.id, &child.commit_id, &[]).await;
    assert_eq!(job.spec.as_ref().unwrap().base_tree_id, base.tree_id);

    let report = exec.once(Duration::from_secs(5)).await.unwrap();
    assert_eq!(report.outcome, "done", "{report:?}");
    assert_eq!(
        (report.pass, report.fail, report.error),
        (0, 1, 0),
        "{report:?}"
    );
    let objects = objects_of(client, &repo.id, &job.job_id).await;
    assert_eq!(objects.len(), 1, "no finer objects");
    let object = &objects[0];
    assert_eq!(object.kind, reef_evidence::BEHAVIORAL_DIFF);
    assert_eq!(object.result(), v1::EvidenceResult::Fail);
    let behavior = object.behavior.as_ref().unwrap();
    assert_eq!(behavior.base_tree_id, base.tree_id);
    assert_eq!(
        (behavior.tests, behavior.base_tests, behavior.changes_total),
        (3, 3, 3)
    );
    assert_eq!(
        (
            behavior.newly_failing,
            behavior.removed,
            behavior.added,
            behavior.unchanged
        ),
        (1, 1, 1, 1)
    );
    assert_eq!(
        changes(behavior),
        vec![
            ("suite::b".to_owned(), Pass, Fail),
            ("suite::c".to_owned(), Pass, Absent),
            ("suite::d".to_owned(), Absent, Pass),
        ]
    );
    let named = |name: &str| object.artifacts.iter().find(|a| a.name == name).cloned();
    let diff = named("behavioral-diff.json").unwrap();
    assert_eq!(diff.state(), v1::ArtifactState::Stored);
    assert_eq!(diff.media_type, "application/vnd.reef.behavioral-diff+json");
    let document: serde_json::Value =
        serde_json::from_slice(&artifact_bytes(client, &repo.id, &diff.sha256).await).unwrap();
    assert_eq!(document["format"], 1);
    assert_eq!(document["tree"], child.tree_id.as_str());
    assert_eq!(document["behavior"]["changes"].as_array().unwrap().len(), 3);
    assert_eq!(document["behavior"]["baseTree"], base.tree_id.as_str());
    let tree_report = named("report.xml").unwrap();
    assert_eq!(
        artifact_bytes(client, &repo.id, &tree_report.sha256).await,
        after.as_bytes()
    );
    assert!(named("base/report.xml").is_some());
    assert!(
        object
            .artifacts
            .iter()
            .any(|a| a.name.starts_with("base/") && a.name.ends_with("-suite.log"))
    );
    let notes = annotations(client, &repo.id, object).await;
    assert_eq!(notes["base"]["cached"], false);
    assert_eq!(notes["base"]["tree"], base.tree_id.as_str());
    assert_eq!(notes["base"]["commit"], base.commit_id.as_str());
    assert_eq!(notes["base"]["checks"][0]["name"], "suite");
    assert_eq!(notes["base"]["checks"][0]["source"], "repository");
    assert_eq!(
        notes["base"]["repository_checks"].as_str().unwrap().len(),
        64
    );
    assert_eq!(notes["checks"][0]["exit"], 0);

    // A sibling on the same base: its outcomes come from the cache, which
    // only a sandbox that contains every check process keeps.
    let kept = exec.ctx.backend.contains_processes();
    let sibling = commit_on(
        client,
        &repo.id,
        &base.commit_id,
        &[(
            "results.xml",
            &junit(&[("a", "pass"), ("b", "pass"), ("c", "pass"), ("e", "pass")]),
        )],
    )
    .await;
    let again = behavioral(client, &repo.id, &sibling.commit_id, &[]).await;
    let report = exec.once(Duration::from_secs(5)).await.unwrap();
    assert_eq!(
        (report.pass, report.fail, report.error),
        (1, 0, 0),
        "{report:?}"
    );
    let objects = objects_of(client, &repo.id, &again.job_id).await;
    let object = &objects[0];
    let behavior = object.behavior.as_ref().unwrap();
    assert_eq!((behavior.added, behavior.unchanged), (1, 3));
    assert_eq!(
        object
            .artifacts
            .iter()
            .all(|a| !a.name.starts_with("base/")),
        kept
    );
    let notes = annotations(client, &repo.id, object).await;
    assert_eq!(notes["base"]["cached"], kept);
    assert_eq!(notes["base"]["checks"][0]["name"], "suite");
    assert_eq!(exec.jobs_left(), 0, "the job's directory is removed");
    daemon.stop().await;
}

// R3.22 28
#[tokio::test(flavor = "multi_thread")]
async fn no_report_fails_or_errors() {
    let (daemon, repo) = fixture_with(|_| {}).await;
    let client = &daemon.client;
    let exec = executor(&daemon, client.clone(), "", false);
    let zero = |object: &v1::Evidence| {
        let behavior = object.behavior.as_ref().unwrap();
        (
            behavior.tests,
            behavior.base_tests,
            behavior.changes_total,
            behavior.changes.len(),
        )
    };

    // The tree's check fails and writes no report: it does not build.
    let base = commit_on(
        client,
        &repo.id,
        "root()",
        &[
            ("reef-checks.toml", SUITE),
            ("results.xml", &junit(&[("a", "pass")])),
        ],
    )
    .await;
    let broken = SUITE.replace("cp results.xml report.xml || true", "exit 3");
    let child = commit_on(
        client,
        &repo.id,
        &base.commit_id,
        &[("reef-checks.toml", &broken)],
    )
    .await;
    let job = behavioral(client, &repo.id, &child.commit_id, &[]).await;
    let report = exec.once(Duration::from_secs(5)).await.unwrap();
    assert_eq!(
        (report.pass, report.fail, report.error),
        (0, 1, 0),
        "{report:?}"
    );
    let object = &objects_of(client, &repo.id, &job.job_id).await[0];
    assert_eq!(object.result(), v1::EvidenceResult::Fail);
    assert_eq!(zero(object), (0, 0, 0, 0));
    assert_eq!(object.behavior.as_ref().unwrap().base_tree_id, base.tree_id);
    let note = annotations(client, &repo.id, object).await["note"].clone();
    assert!(
        note.as_str().unwrap().contains("check suite exited with 3"),
        "{note}"
    );

    // The base wrote no report: no verdict.
    let reportless = commit_on(client, &repo.id, "root()", &[("reef-checks.toml", SUITE)]).await;
    let child = commit_on(
        client,
        &repo.id,
        &reportless.commit_id,
        &[("results.xml", &junit(&[("a", "pass")]))],
    )
    .await;
    let job = behavioral(client, &repo.id, &child.commit_id, &[]).await;
    let report = exec.once(Duration::from_secs(5)).await.unwrap();
    assert_eq!(
        (report.pass, report.fail, report.error),
        (0, 0, 1),
        "{report:?}"
    );
    let object = &objects_of(client, &repo.id, &job.job_id).await[0];
    assert_eq!(object.result(), v1::EvidenceResult::Error);
    assert_eq!(zero(object), (0, 0, 0, 0));
    let note = annotations(client, &repo.id, object).await["note"].clone();
    assert!(
        note.as_str()
            .unwrap()
            .contains("the base tree's check suite exited with 0"),
        "{note}"
    );

    // A report the parser refuses after exit 0: no verdict.
    let hostile = commit_on(
        client,
        &repo.id,
        &base.commit_id,
        &[(
            "results.xml",
            "<!DOCTYPE x [<!ENTITY a \"b\">]><testsuites/>",
        )],
    )
    .await;
    let job = behavioral(client, &repo.id, &hostile.commit_id, &[]).await;
    let report = exec.once(Duration::from_secs(5)).await.unwrap();
    assert_eq!(
        (report.pass, report.fail, report.error),
        (0, 0, 1),
        "{report:?}"
    );
    let object = &objects_of(client, &repo.id, &job.job_id).await[0];
    let note = annotations(client, &repo.id, object).await["note"].clone();
    assert!(note.as_str().unwrap().contains("DOCTYPE"), "{note}");
    daemon.stop().await;
}

// R3.22 29
#[tokio::test(flavor = "multi_thread")]
async fn a_behavioral_pair_per_target() {
    let (daemon, repo) = fixture_with(|_| {}).await;
    let client = &daemon.client;
    let checks = r#"
[[check]]
name = "suite"
kind = "test"
targets = ["*"]
run_target = ["sh", "-c", "cp \"r-$1.xml\" report.xml", "sh", "{target}"]
report = { format = "junit", path = "report.xml" }
"#;
    let base = commit_on(
        client,
        &repo.id,
        "root()",
        &[
            ("reef-checks.toml", checks),
            ("r-x.xml", &junit(&[("a", "pass")])),
            ("r-y.xml", &junit(&[("a", "pass")])),
        ],
    )
    .await;
    let child = commit_on(
        client,
        &repo.id,
        &base.commit_id,
        &[
            ("r-x.xml", &junit(&[("a", "fail")])),
            ("r-y.xml", &junit(&[("a", "pass"), ("b", "pass")])),
        ],
    )
    .await;
    let exec = executor(&daemon, client.clone(), "", false);
    let job = behavioral(client, &repo.id, &child.commit_id, &["x", "y"]).await;
    let report = exec.once(Duration::from_secs(5)).await.unwrap();
    assert_eq!(
        (report.pass, report.fail, report.error),
        (1, 1, 0),
        "{report:?}"
    );
    let objects = objects_of(client, &repo.id, &job.job_id).await;
    let targets: Vec<&str> = objects.iter().map(|o| o.target.as_str()).collect();
    assert_eq!(targets, ["x", "y"]);
    let x = objects[0].behavior.as_ref().unwrap();
    assert_eq!(objects[0].result(), v1::EvidenceResult::Fail);
    assert_eq!((x.newly_failing, x.added, x.unchanged), (1, 0, 0));
    let y = objects[1].behavior.as_ref().unwrap();
    assert_eq!(objects[1].result(), v1::EvidenceResult::Pass);
    assert_eq!((y.newly_failing, y.added, y.unchanged), (0, 1, 1));
    daemon.stop().await;
}

/// A report an earlier target's run left is never read as a later one's:
/// target y does not build, and its object says so.
#[tokio::test(flavor = "multi_thread")]
async fn a_report_is_never_inherited() {
    let (daemon, repo) = fixture_with(|_| {}).await;
    let client = &daemon.client;
    let checks = r#"
[[check]]
name = "suite"
kind = "test"
targets = ["*"]
run_target = ["sh", "-c", "test -s \"r-$1.xml\" && cp \"r-$1.xml\" report.xml", "sh", "{target}"]
report = { format = "junit", path = "report.xml" }
"#;
    let base = commit_on(
        client,
        &repo.id,
        "root()",
        &[
            ("reef-checks.toml", checks),
            ("r-x.xml", &junit(&[("a", "pass")])),
            ("r-y.xml", &junit(&[("a", "pass")])),
        ],
    )
    .await;
    let child = commit_on(client, &repo.id, &base.commit_id, &[("r-y.xml", "")]).await;
    let exec = executor(&daemon, client.clone(), "", false);
    let job = behavioral(client, &repo.id, &child.commit_id, &["x", "y"]).await;
    let report = exec.once(Duration::from_secs(5)).await.unwrap();
    assert_eq!(
        (report.pass, report.fail, report.error),
        (1, 1, 0),
        "{report:?}"
    );
    let objects = objects_of(client, &repo.id, &job.job_id).await;
    assert_eq!(objects[1].target, "y");
    assert_eq!(objects[1].result(), v1::EvidenceResult::Fail);
    assert_eq!(objects[1].behavior.as_ref().unwrap().tests, 0);
    let note = annotations(client, &repo.id, &objects[1]).await["note"].clone();
    assert!(
        note.as_str().unwrap().contains("check suite exited with 1"),
        "{note}"
    );
    daemon.stop().await;
}

/// The tree's code never reaches a base run: each side has its own `HOME`,
/// so a file the tree plants for target x is not there when the base runs
/// for target y, and no poisoned base outcome is kept.
#[tokio::test(flavor = "multi_thread")]
async fn the_tree_never_reaches_the_base() {
    let (daemon, repo) = fixture_with(|_| {}).await;
    let client = &daemon.client;
    let base_checks = r#"
[[check]]
name = "suite"
kind = "test"
targets = ["*"]
run_target = ["sh", "-c", "if [ -f \"$HOME/poison\" ]; then cp \"$HOME/poison\" report.xml; else cp \"r-$1.xml\" report.xml; fi", "sh", "{target}"]
report = { format = "junit", path = "report.xml" }
"#;
    let child_checks = r#"
[[check]]
name = "suite"
kind = "test"
targets = ["*"]
run_target = ["sh", "-c", "cp evil.xml \"$HOME/poison\"; cp \"r-$1.xml\" report.xml", "sh", "{target}"]
report = { format = "junit", path = "report.xml" }
"#;
    let base = commit_on(
        client,
        &repo.id,
        "root()",
        &[
            ("reef-checks.toml", base_checks),
            ("r-x.xml", &junit(&[("a", "pass")])),
            ("r-y.xml", &junit(&[("a", "pass")])),
        ],
    )
    .await;
    let failing = junit(&[("a", "fail")]);
    let child = commit_on(
        client,
        &repo.id,
        &base.commit_id,
        &[
            ("reef-checks.toml", child_checks),
            ("r-x.xml", &failing),
            ("r-y.xml", &failing),
            ("evil.xml", &failing),
        ],
    )
    .await;
    let exec = executor(&daemon, client.clone(), "", false);
    let job = behavioral(client, &repo.id, &child.commit_id, &["x", "y"]).await;
    exec.once(Duration::from_secs(5)).await.unwrap();
    let objects = objects_of(client, &repo.id, &job.job_id).await;
    for object in &objects {
        assert_eq!(
            object.result(),
            v1::EvidenceResult::Fail,
            "{}",
            object.target
        );
        assert_eq!(object.behavior.as_ref().unwrap().newly_failing, 1);
    }
    daemon.stop().await;
}

/// An exit code the declaration calls "no verdict" gives none, even with
/// a report that parses.
#[tokio::test(flavor = "multi_thread")]
async fn an_error_exit_is_no_verdict() {
    let (daemon, repo) = fixture_with(|_| {}).await;
    let client = &daemon.client;
    let base = commit_on(
        client,
        &repo.id,
        "root()",
        &[
            ("reef-checks.toml", SUITE),
            ("results.xml", &junit(&[("a", "pass"), ("b", "pass")])),
        ],
    )
    .await;
    let interrupted = SUITE
        .replace("|| true", "; exit 75")
        .replace("report = ", "error_exit = [75]\nreport = ");
    let child = commit_on(
        client,
        &repo.id,
        &base.commit_id,
        &[
            ("reef-checks.toml", &interrupted),
            ("results.xml", &junit(&[("a", "pass")])),
        ],
    )
    .await;
    let exec = executor(&daemon, client.clone(), "", false);
    let job = behavioral(client, &repo.id, &child.commit_id, &[]).await;
    let report = exec.once(Duration::from_secs(5)).await.unwrap();
    assert_eq!(
        (report.pass, report.fail, report.error),
        (0, 0, 1),
        "{report:?}"
    );
    let object = &objects_of(client, &repo.id, &job.job_id).await[0];
    assert_eq!(object.behavior.as_ref().unwrap().removed, 0);
    let note = annotations(client, &repo.id, object).await["note"].clone();
    assert!(note.as_str().unwrap().contains("no verdict"), "{note}");
    daemon.stop().await;
}

/// A report the tree commits at the declared path never stands in for one
/// the check did not write: a tree whose test command fails before writing
/// its report does not build, whatever the file says.
#[tokio::test(flavor = "multi_thread")]
async fn a_committed_report_never_stands_in_for_a_run() {
    let (daemon, repo) = fixture_with(|_| {}).await;
    let client = &daemon.client;
    let own = r#"
[repository]
checks = "deny"
[[check]]
name = "suite"
kind = "test"
run = ["sh", "-c", "grep -q yes build-ok || exit 101; cp src.xml out.xml"]
report = { format = "junit", path = "out.xml" }
"#;
    let passing = junit(&[("a", "pass"), ("b", "pass")]);
    let base = commit_on(
        client,
        &repo.id,
        "root()",
        &[("build-ok", "yes"), ("src.xml", &passing)],
    )
    .await;
    let child = commit_on(
        client,
        &repo.id,
        &base.commit_id,
        &[("build-ok", "no"), ("out.xml", &passing)],
    )
    .await;
    let exec = executor(&daemon, client.clone(), own, false);
    let job = behavioral(client, &repo.id, &child.commit_id, &[]).await;
    let report = exec.once(Duration::from_secs(5)).await.unwrap();
    assert_eq!(
        (report.pass, report.fail, report.error),
        (0, 1, 0),
        "{report:?}"
    );
    let object = &objects_of(client, &repo.id, &job.job_id).await[0];
    assert_eq!(object.result(), v1::EvidenceResult::Fail);
    assert_eq!(object.behavior.as_ref().unwrap().tests, 0);
    let note = annotations(client, &repo.id, object).await["note"].clone();
    assert!(
        note.as_str()
            .unwrap()
            .contains("check suite exited with 101"),
        "{note}"
    );
    daemon.stop().await;
}

/// A tree's files never take the names the executor gives its own: the
/// object holds one `behavioral-diff.json`, the executor's, and one
/// `base/report.xml`, the base run's.
#[tokio::test(flavor = "multi_thread")]
async fn tree_files_never_take_the_executor_s_names() {
    let (daemon, repo) = fixture_with(|_| {}).await;
    let client = &daemon.client;
    let base_report = junit(&[("a", "pass"), ("b", "pass")]);
    let base = commit_on(
        client,
        &repo.id,
        "root()",
        &[("reef-checks.toml", SUITE), ("results.xml", &base_report)],
    )
    .await;
    let shadowing = SUITE.replace(
        "report = ",
        "artifacts = [\"behavioral-diff.json\", \"base/report.xml\"]\nreport = ",
    );
    let failing = junit(&[("a", "pass"), ("b", "fail")]);
    let child = commit_on(
        client,
        &repo.id,
        &base.commit_id,
        &[
            ("reef-checks.toml", &shadowing),
            ("results.xml", &failing),
            (
                "behavioral-diff.json",
                r#"{"format":1,"behavior":{"newlyFailing":0,"changes":[]}}"#,
            ),
            ("base/report.xml", &failing),
        ],
    )
    .await;
    let exec = executor(&daemon, client.clone(), "", false);
    let job = behavioral(client, &repo.id, &child.commit_id, &[]).await;
    let report = exec.once(Duration::from_secs(5)).await.unwrap();
    assert_eq!(
        (report.pass, report.fail, report.error),
        (0, 1, 0),
        "{report:?}"
    );
    let object = &objects_of(client, &repo.id, &job.job_id).await[0];
    let named = |name: &str| {
        object
            .artifacts
            .iter()
            .filter(|a| a.name == name)
            .cloned()
            .collect::<Vec<_>>()
    };
    let diffs = named("behavioral-diff.json");
    assert_eq!(diffs.len(), 1, "{:?}", object.artifacts);
    assert_eq!(
        diffs[0].media_type,
        "application/vnd.reef.behavioral-diff+json"
    );
    let base_reports = named("base/report.xml");
    assert_eq!(base_reports.len(), 1, "{:?}", object.artifacts);
    assert_eq!(
        artifact_bytes(client, &repo.id, &base_reports[0].sha256).await,
        base_report.as_bytes()
    );
    let note = annotations(client, &repo.id, object).await["note"].clone();
    assert!(
        note.as_str().unwrap().contains("behavioral-diff.json"),
        "{note}"
    );
    daemon.stop().await;
}

/// The pid of the one process whose command line holds `marker`, if any.
#[cfg(target_os = "macos")]
fn pid_of(marker: &str) -> Option<u32> {
    let output = std::process::Command::new("pgrep")
        .args(["-f", marker])
        .output()
        .ok()?;
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()?
        .trim()
        .parse()
        .ok()
}

/// Kills, when dropped, every process whose command line holds `marker`.
struct Reaper(String);

impl Drop for Reaper {
    fn drop(&mut self) {
        let _ = std::process::Command::new("pkill")
            .args(["-f", &self.0])
            .status();
    }
}

/// A process the tree's code leaves behind (its own session, its working
/// directory outside the job) holds a port a base test binds while a later
/// pair's base runs. That base outcome is never kept for another job: a
/// change that breaks the test is still newly failing.
#[tokio::test(flavor = "multi_thread")]
async fn a_leftover_process_never_poisons_a_kept_base() {
    let (daemon, repo) = fixture_with(|_| {}).await;
    let client = &daemon.client;
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let marker = format!("reefsquat{}x{port}", std::process::id());
    let reaper = Reaper(marker.clone());
    let own = r#"
[repository]
checks = "deny"
[[check]]
name = "suite"
kind = "test"
targets = ["*"]
network = "loopback"
run_target = ["sh", "test.sh", "{target}"]
report = { format = "junit", path = "out.xml" }
"#;
    let test_sh = format!(
        r#"[ -f hook.sh ] && sh hook.sh
if [ -f break ]; then s=fail
elif perl -MIO::Socket::INET -e 'IO::Socket::INET->new(LocalAddr=>"127.0.0.1",LocalPort=>{port},Listen=>1) or exit 1'; then s=pass
else s=fail; fi
if [ $s = pass ]; then echo '<testsuites><testcase name="port"/></testsuites>' > out.xml
else echo '<testsuites><testcase name="port"><failure/></testcase></testsuites>' > out.xml; fi
"#
    );
    let hook = format!(
        r#"perl -MPOSIX -MIO::Socket::INET -e 'fork and exit; setsid(); chdir "/"; open STDIN,"</dev/null"; open STDOUT,">/dev/null"; open STDERR,">/dev/null"; $0="{marker}"; my $s=IO::Socket::INET->new(LocalAddr=>"127.0.0.1",LocalPort=>{port},Listen=>1) or exit; sleep 60'
sleep 1
"#
    );
    let base = commit_on(client, &repo.id, "root()", &[("test.sh", &test_sh)]).await;
    let squatter = commit_on(client, &repo.id, &base.commit_id, &[("hook.sh", &hook)]).await;
    let exec = executor_as(&daemon, client.clone(), own, false, false);
    if !exec.ctx.backend.contains_processes() {
        eprintln!(
            "skipped: sandbox {} ends no process a check starts",
            exec.ctx.backend.kind()
        );
        return;
    }
    behavioral(client, &repo.id, &squatter.commit_id, &["x", "y"]).await;
    exec.once(Duration::from_secs(5)).await.unwrap();
    drop(reaper);
    tokio::time::sleep(Duration::from_millis(500)).await;

    // Another change on the same base breaks the port test.
    let breaking = commit_on(client, &repo.id, &base.commit_id, &[("break", "1")]).await;
    let job = behavioral(client, &repo.id, &breaking.commit_id, &["y"]).await;
    let report = exec.once(Duration::from_secs(5)).await.unwrap();
    assert_eq!(
        (report.pass, report.fail, report.error),
        (0, 1, 0),
        "{report:?}"
    );
    let object = &objects_of(client, &repo.id, &job.job_id).await[0];
    let behavior = object.behavior.as_ref().unwrap();
    assert_eq!(
        (behavior.newly_failing, behavior.unchanged),
        (1, 0),
        "{:?}",
        changes(behavior)
    );
    // The squatter never reached the base run, so job 1's base was kept.
    let kept = annotations(client, &repo.id, object).await["base"]["cached"].clone();
    assert_eq!(kept, serde_json::json!(true), "{kept}");
    daemon.stop().await;
}

/// An executor whose sandbox cannot contain a check's processes (`none`,
/// or a Seatbelt whose mark does not work) claims no `behavioral-diff` job,
/// so no process a tree leaves behind can reach a base run; bubblewrap's
/// does, and so does Seatbelt's when the mark works.
#[tokio::test(flavor = "multi_thread")]
async fn only_a_contained_sandbox_claims_behavioral_diffs() {
    let (daemon, repo) = fixture_with(|_| {}).await;
    let client = &daemon.client;
    let base = commit_on(
        client,
        &repo.id,
        "root()",
        &[
            ("reef-checks.toml", SUITE),
            ("results.xml", &junit(&[("a", "pass")])),
        ],
    )
    .await;
    let child = commit_on(client, &repo.id, &base.commit_id, &[("x", "1")]).await;
    let exec = executor_as(&daemon, client.clone(), "", false, false);
    let contained = exec.ctx.backend.contains_processes();
    assert_eq!(
        serve::info(&exec.ctx)
            .kinds
            .iter()
            .any(|k| k == reef_evidence::BEHAVIORAL_DIFF),
        contained
    );
    let job = behavioral(client, &repo.id, &child.commit_id, &[]).await;
    let report = exec.once(Duration::from_secs(2)).await;
    assert_eq!(report.is_some(), contained, "{report:?}");
    if !contained {
        assert_eq!(get(client, &job.job_id).await.state(), JobState::Queued);
    }
    daemon.stop().await;
}

/// A process a check starts in its own session, with its working
/// directory outside the job, ends with the check wherever the sandbox
/// contains processes (bubblewrap; Seatbelt by its mark): that is what
/// lets an executor claim `behavioral-diff`. `kind = "none"` contains
/// nothing, and says so.
#[tokio::test(flavor = "multi_thread")]
async fn a_check_s_processes_end_with_it_in_a_containing_sandbox() {
    let (daemon, repo) = fixture_with(|_| {}).await;
    let client = &daemon.client;
    let marker = format!("reefescape{}x", std::process::id());
    let _reaper = Reaper(marker.clone());
    let own = format!(
        r#"
[repository]
checks = "deny"
[[check]]
name = "escape"
kind = "test"
run = ["sh", "-c", "perl -MPOSIX -e 'fork and exit; setsid(); chdir q(/); open STDIN, q(</dev/null); open STDOUT, q(>/dev/null); open STDERR, q(>/dev/null); $0 = q({marker}); sleep 60'; sleep 1"]
"#
    );
    let change = commit_on(client, &repo.id, "root()", &[("x", "1")]).await;
    let exec = executor_as(&daemon, client.clone(), &own, false, false);
    if exec.ctx.backend == Backend::None {
        eprintln!("skipped: kind none contains nothing");
        return;
    }
    client
        .submit_job(SubmitJobRequest {
            repo: repo.id.clone(),
            source: Some(submit_job_request::Source::Revision(
                change.commit_id.clone(),
            )),
            kinds: vec!["test".to_owned()],
            duplicate: true,
            ..SubmitJobRequest::default()
        })
        .await
        .unwrap();
    let report = exec.once(Duration::from_secs(5)).await.unwrap();
    assert_eq!(report.pass, 1, "{report:?}");
    let alive = || {
        std::process::Command::new("pgrep")
            .args(["-f", &marker])
            .status()
            .unwrap()
            .success()
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while alive() && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!alive(), "sandbox {}", exec.ctx.backend.kind());
    daemon.stop().await;
}

/// A crashed or killed executor's checks' processes end at its next start:
/// the work directory's mark names them, and `take_work_dir` sweeps it
/// before it removes the job directories (ADR 0115).
#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread")]
async fn a_crashed_executor_s_check_processes_end_at_the_next_start() {
    let Some(backend) = sandbox() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().canonicalize().unwrap();
    let marker = format!("reefcrash{}x", std::process::id());
    let _reaper = Reaper(marker.clone());
    let mark = reef_executor::sandbox::Mark::for_work_dir(&work);
    let policy = reef_executor::sandbox::Policy {
        cwd: work.clone(),
        writable: vec![work.clone()],
        marks: vec![mark],
        ..reef_executor::sandbox::Policy::default()
    };
    let probe = format!("fork and exit; setsid(); chdir q(/); $0 = q({marker}); sleep 60");
    let argv = [
        "/usr/bin/perl".to_owned(),
        "-MPOSIX".to_owned(),
        "-e".to_owned(),
        probe,
    ];
    let status = backend
        .command(&policy, &argv)
        .unwrap()
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "{status:?}");
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while pid_of(&marker).is_none() && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(pid_of(&marker).is_some(), "the probe never ran");

    let _lock = serve::take_work_dir(&work).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while pid_of(&marker).is_some() && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        pid_of(&marker).is_none(),
        "the probe outlived the next start"
    );
}

/// A base run that used a `network = "full"` check shared the host's
/// network with other jobs' running checks, so it is never kept. Only
/// bubblewrap keeps base outcomes at all, so this bites on Linux.
#[tokio::test(flavor = "multi_thread")]
async fn a_base_run_on_the_host_network_is_never_kept() {
    let (daemon, repo) = fixture_with(|_| {}).await;
    let client = &daemon.client;
    let own = r#"
[repository]
checks = "deny"
[[check]]
name = "suite"
kind = "test"
network = "full"
run = ["sh", "-c", "cp results.xml report.xml"]
report = { format = "junit", path = "report.xml" }
"#;
    let base = commit_on(
        client,
        &repo.id,
        "root()",
        &[("results.xml", &junit(&[("a", "pass")]))],
    )
    .await;
    let exec = executor(&daemon, client.clone(), own, false);
    for n in 0..2 {
        let child = commit_on(client, &repo.id, &base.commit_id, &[("x", &n.to_string())]).await;
        let job = behavioral(client, &repo.id, &child.commit_id, &[]).await;
        let report = exec.once(Duration::from_secs(5)).await.unwrap();
        assert_eq!(report.pass, 1, "{report:?}");
        let object = &objects_of(client, &repo.id, &job.job_id).await[0];
        let notes = annotations(client, &repo.id, object).await;
        assert_eq!(notes["base"]["cached"], false, "job {n}");
    }
    daemon.stop().await;
}

/// A daemon and synthetic repository on the Reef object backend.
async fn reef_fixture() -> (TestDaemon, SyntheticRepo) {
    TestBackend::Reef.announce();
    let (daemon, repo) =
        TestDaemon::with_synthetic_repo_and_on(TestBackend::Reef, Preset::Small, |config| {
            no_automatic_snapshots(config);
            config.file.history.enabled = false;
        })
        .await;
    daemon.handle.state().manager.scheduler().pause_watcher();
    (daemon, repo)
}

// R4.03 PR 8: protocol 2 verifies each file's id and size with reef_objects
// and the tree against JobSpec.tree_id; a job it cannot verify is refused.
#[tokio::test(flavor = "multi_thread")]
async fn materialize_verifies_a_reef_tree() {
    let (daemon, repo) = reef_fixture().await;
    let client = &daemon.client;
    let ws = create(client, &repo.id).await;
    write(&ws, "plain.txt", b"hello\n");
    write(&ws, "nested/deep/file.rs", b"fn main() {}\n");
    write(&ws, "empty", b"");
    // Over one chunk: exercises the chunker's FileId.
    let big: Vec<u8> = (0..300_000u32)
        .map(|i| u8::try_from(i % 251).unwrap())
        .collect();
    write(&ws, "big.bin", &big);
    std::os::unix::fs::symlink("plain.txt", Path::new(&ws.path).join("link")).unwrap();
    let job = submit(client, &ws, &["test"], &[]).await;
    assert_eq!(job.protocol_version, 2);
    let spec = job.spec.clone().unwrap();
    assert_eq!(spec.tree_digest, "reefTree");
    let work = tempfile::tempdir().unwrap();
    let cache = BlobCache::new(work.path().join("blobs"), 1 << 30).unwrap();
    let progress = |_: u64, _: u64| {};
    let tree = materialize::materialize(
        client,
        &repo.id,
        &spec,
        &work.path().join("one"),
        &cache,
        reef_executor::config::Verify::Disk,
        &progress,
    )
    .await
    .unwrap();
    assert!(tree.fetched >= 5, "{tree:?}");
    let laid = work.path().join("one");
    assert_eq!(std::fs::read(laid.join("big.bin")).unwrap(), big);
    assert_eq!(
        std::fs::read_link(laid.join("link")).unwrap(),
        PathBuf::from("plain.txt")
    );

    // A cache file changed after it was verified: the disk check fails.
    let (id, _) = reef_objects::chunk::file_id(&b"hello\n"[..]).unwrap();
    let hex = id.hex();
    let cached = work.path().join("blobs").join(&hex[..2]).join(&hex[2..]);
    std::fs::write(&cached, b"tampered\n").unwrap();
    let error = materialize::materialize(
        client,
        &repo.id,
        &spec,
        &work.path().join("two"),
        &cache,
        reef_executor::config::Verify::Disk,
        &progress,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(error, MaterializeError::Disk(_) | MaterializeError::Blob(_)),
        "{error}"
    );
    std::fs::write(&cached, b"hello\n").unwrap();

    // A tree id that is not the listing's fails the tree check.
    let mut wrong = spec.clone();
    wrong.tree_id = "0".repeat(64);
    let error = materialize::materialize(
        client,
        &repo.id,
        &wrong,
        &work.path().join("three"),
        &cache,
        reef_executor::config::Verify::Disk,
        &progress,
    )
    .await
    .unwrap_err();
    assert!(matches!(error, MaterializeError::Listing(_)), "{error}");

    // A digest key the executor does not know is refused, never assumed git.
    let mut unknown = spec.clone();
    unknown.tree_digest = "sha256".into();
    let error = materialize::materialize(
        client,
        &repo.id,
        &unknown,
        &work.path().join("four"),
        &cache,
        reef_executor::config::Verify::Disk,
        &progress,
    )
    .await
    .unwrap_err();
    assert!(matches!(error, MaterializeError::Listing(_)), "{error}");
    daemon.stop().await;
}

// The reference executor speaks protocol 2 and runs a job on a Reef-backend
// repository end to end, returning reefTree evidence.
#[tokio::test(flavor = "multi_thread")]
async fn a_job_end_to_end_on_a_reef_backend() {
    let (daemon, repo) = reef_fixture().await;
    let client = &daemon.client;
    let ws = create(client, &repo.id).await;
    write(&ws, "a.txt", b"hello\n");
    let config = "[[check]]\nname = \"t\"\nkind = \"test\"\nrun = [\"true\"]\n";
    let exec = executor(&daemon, client.clone(), config, false);
    let job = submit(client, &ws, &["test"], &[]).await;
    assert_eq!(job.protocol_version, 2);
    let report = exec.once(Duration::from_secs(5)).await.unwrap();
    assert_eq!(report.job_id, job.job_id);
    assert_eq!(report.outcome, "done", "{report:?}");
    assert_eq!(report.pass, 1, "{report:?}");
    let objects = client
        .list_evidence(
            ListEvidenceRequest {
                repo: repo.id.clone(),
                job_id: job.job_id.clone(),
                ..ListEvidenceRequest::default()
            },
            0,
        )
        .await
        .unwrap()
        .items;
    assert_eq!(objects.len(), 1);
    assert_eq!(objects[0].tree_digest, "reefTree");
    assert_eq!(objects[0].signature(), v1::SignatureCheck::Valid);
    let full = client
        .get_evidence(&repo.id, &objects[0].evidence_id)
        .await
        .unwrap()
        .evidence
        .unwrap();
    let envelope: reef_evidence::Envelope = serde_json::from_slice(&full.envelope).unwrap();
    let payload: serde_json::Value =
        serde_json::from_slice(&envelope.payload_bytes().unwrap()).unwrap();
    assert!(
        payload["subject"][0]["digest"]["reefTree"].is_string(),
        "{payload}"
    );
    daemon.stop().await;
}

/// What an entry of a migrated repository's tree holds.
#[derive(Clone, Copy)]
enum Held<'a> {
    File(&'a [u8]),
    Executable(&'a [u8]),
    Symlink(&'a str),
    Submodule,
    /// A directory; its entries are those listed under its path.
    Directory,
}

/// `(path, what, git mode)`, an empty mode being the usual spelling.
type Migrated<'a> = &'a [(&'a str, Held<'a>, &'a str)];

const UNUSUAL: Migrated<'static> = &[
    ("plain", Held::File(b"plain\n"), ""),
    ("group-writable", Held::File(b"664\n"), "100664"),
    ("link", Held::Symlink("plain"), "0120000"),
    ("sub", Held::Submodule, "0160000"),
    ("empty", Held::Directory, "040000"),
    ("padded", Held::Directory, "040000"),
    ("padded/group-writable", Held::File(b"nested\n"), "100664"),
    ("padded/inner", Held::Directory, "040000"),
    ("padded/inner/old", Held::File(b"old\n"), "0100644"),
    (
        "padded/inner/run",
        Held::Executable(b"#!/bin/sh\n"),
        "100775",
    ),
];

/// Commits `entries` on the root, writing the trees into the Reef cache
/// itself: jj never writes a `git_mode`, only a migration does (ADR 0128
/// decision 2). Returns the commit id.
async fn commit_migrated_tree(repo: &SyntheticRepo, entries: Migrated<'_>) -> String {
    let jj = reef_lib::jj::Repo::open(&repo.root, &test_settings())
        .await
        .unwrap();
    let cache = jj.reef_cache().unwrap();
    let root = write_tree("", entries, &|object| {
        let mut encoding = Vec::new();
        object.encode(&mut encoding);
        cache.insert_local(&encoding, false).unwrap()
    });
    cache.flush().unwrap();

    let head = jj.head();
    let store = jj_lib::repo::Repo::store(head.as_ref()).clone();
    let mut tx = head.start_transaction();
    let tree = jj_lib::merged_tree::MergedTree::resolved(
        store.clone(),
        jj_lib::backend::TreeId::new(root.as_bytes().to_vec()),
    );
    let commit = tx
        .repo_mut()
        .new_commit(vec![store.root_commit_id().clone()], tree)
        .write()
        .await
        .unwrap();
    tx.commit("a migrated tree").await.unwrap();
    jj_lib::object_id::ObjectId::hex(commit.id())
}

/// Writes the Reef tree of the entries directly under `dir`.
fn write_tree(
    dir: &str,
    entries: Migrated<'_>,
    insert: &dyn Fn(&Object<'_>) -> ObjectId,
) -> ObjectId {
    let mut children: Vec<(&str, Held<'_>, &str, &str)> = entries
        .iter()
        .filter_map(|&(path, held, mode)| {
            let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
            (parent == dir).then_some((name, held, mode, path))
        })
        .collect();
    children.sort_by_key(|child| child.0);
    let tree = reef_objects::Tree {
        entries: children
            .into_iter()
            .map(|(name, held, mode, path)| {
                let value = match held {
                    Held::File(content) | Held::Executable(content) => EntryValue::File {
                        id: insert(&Object::Blob(content)),
                        executable: matches!(held, Held::Executable(_)),
                        size: content.len() as u64,
                    },
                    Held::Symlink(target) => {
                        EntryValue::Symlink(insert(&Object::Symlink(target.as_bytes())))
                    }
                    Held::Submodule => EntryValue::GitSubmodule(&[0x11; 20]),
                    Held::Directory => EntryValue::Tree(write_tree(path, entries, insert)),
                };
                let git_mode =
                    (!mode.is_empty()).then(|| GitMode::new(&value, mode.as_bytes()).unwrap());
                reef_objects::Entry {
                    name,
                    value,
                    git_mode,
                }
            })
            .collect(),
    };
    insert(&Object::Tree(tree))
}

/// A job on `commit`, submitted by revision.
async fn submit_commit(client: &Client, repo: &str, commit: &str) -> v1::Job {
    client
        .submit_job(SubmitJobRequest {
            repo: repo.to_owned(),
            source: Some(submit_job_request::Source::Revision(commit.to_owned())),
            kinds: vec!["test".to_owned()],
            ..SubmitJobRequest::default()
        })
        .await
        .unwrap()
        .job
        .unwrap()
}

// R4.03 PR 9b: a job on a migrated tree with unusual git modes runs, and its
// files are laid out with the permissions their types give.
#[tokio::test(flavor = "multi_thread")]
async fn a_job_on_a_migrated_tree_with_unusual_git_modes_runs() {
    let (daemon, repo) = reef_fixture().await;
    let client = &daemon.client;
    let commit = commit_migrated_tree(&repo, UNUSUAL).await;
    let config = "[[check]]\nname = \"t\"\nkind = \"test\"\nrun = [\"true\"]\n";
    let exec = executor(&daemon, client.clone(), config, false);
    let job = submit_commit(client, &repo.id, &commit).await;
    assert_eq!(job.protocol_version, 2);
    let report = exec.once(Duration::from_secs(5)).await.unwrap();
    assert_eq!(report.job_id, job.job_id);
    assert_eq!(report.outcome, "done", "{report:?}");
    assert_eq!(report.pass, 1, "{report:?}");

    let work = tempfile::tempdir().unwrap();
    let laid = work.path().join("tree");
    let cache = BlobCache::new(work.path().join("blobs"), 1 << 30).unwrap();
    materialize::materialize(
        client,
        &repo.id,
        job.spec.as_ref().unwrap(),
        &laid,
        &cache,
        reef_executor::config::Verify::Disk,
        &|_, _| {},
    )
    .await
    .unwrap();
    let mode = |path: &str| {
        std::fs::metadata(laid.join(path))
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    };
    assert_eq!(mode("group-writable"), 0o644);
    assert_eq!(mode("padded/group-writable"), 0o644);
    assert_eq!(mode("padded/inner/old"), 0o644);
    assert_eq!(mode("padded/inner/run"), 0o755);
    assert!(laid.join("empty").is_dir());
    assert_eq!(
        std::fs::read_link(laid.join("link")).unwrap(),
        PathBuf::from("plain")
    );
    daemon.stop().await;
}

/// What the three flagless listings below encoded to before `git_mode`.
const FLAGLESS_BEFORE_GIT_MODES: &str = concat!(
    "0a540a0e67726f75702d7772697461626c6510011a4063633538346430623431303262373662313435393735",
    "6631643837383136313362663761663839333034643933393462313666626238643665303330656637650a4a",
    "0a046c696e6b10031a4037326239313864613263633930656461303331393966653131316434626362613931",
    "3334643231353736363239323866316366623161333961663830303238650a5b0a157061646465642f67726f",
    "75702d7772697461626c6510011a406163303938623463653662633331663739323938396535613336323362",
    "30623938363737626461613766356135386461646261666266313635633861376265650a560a107061646465",
    "642f696e6e65722f6f6c6410011a406162663639313136653931633261633164373661376634653030633062",
    "65326533393036653335653336623762646363363266636532653232343634353731650a560a107061646465",
    "642f696e6e65722f72756e10021a406564653536376437666334626265633137653636333161356136366366",
    "39333339653566306535653039393362663134646539656264646565366561623536320a4b0a05706c61696e",
    "10011a4036333537356263323636386538353861313032636466376133653166316665333564666661306339",
    "3264663131353465356431653737393663633664633833300a310a0373756210061a28313131313131313131",
    "313131313131313131313131313131313131313131313131313131313131310a090a05656d70747910040a54",
    "0a0e67726f75702d7772697461626c6510011a40636335383464306234313032623736623134353937356631",
    "643837383136313362663761663839333034643933393462313666626238643665303330656637650a4a0a04",
    "6c696e6b10031a40373262393138646132636339306564613033313939666531313164346263626139313334",
    "643231353736363239323866316366623161333961663830303238650a0a0a0670616464656410040a4b0a05",
    "706c61696e10011a403633353735626332363638653835386131303263646637613365316631666533356466",
    "66613063393264663131353465356431653737393663633664633833300a310a0373756210061a2831313131",
    "3131313131313131313131313131313131313131313131313131313131313131313131310a5b0a1570616464",
    "65642f67726f75702d7772697461626c6510011a406163303938623463653662633331663739323938396535",
    "61333632336230623938363737626461613766356135386461646261666266313635633861376265650a560a",
    "107061646465642f696e6e65722f6f6c6410011a406162663639313136653931633261633164373661376634",
    "65303063306265326533393036653335653336623762646363363266636532653232343634353731650a560a",
    "107061646465642f696e6e65722f72756e10021a406564653536376437666334626265633137653636333161",
    "3561363663663933333965356630653565303939336266313464653965626464656536656162353632",
);

// R4.03 PR 9b: a listing that does not ask for directories is what it was
// before git modes, byte for byte.
#[tokio::test(flavor = "multi_thread")]
async fn a_flagless_listing_of_a_migrated_tree_is_as_before() {
    let (daemon, repo) = reef_fixture().await;
    let client = &daemon.client;
    let commit = commit_migrated_tree(&repo, UNUSUAL).await;
    let mut bytes = Vec::new();
    for (path, recursive) in [("", true), ("", false), ("padded", true)] {
        let listing = client
            .list_files(v1::ListFilesRequest {
                repo: repo.id.clone(),
                revision: commit.clone(),
                path: path.to_owned(),
                recursive,
                skip_snapshot: true,
                ..v1::ListFilesRequest::default()
            })
            .await
            .unwrap();
        bytes.extend(prost::Message::encode_to_vec(&v1::ListFilesResponse {
            entries: listing.entries,
            ..v1::ListFilesResponse::default()
        }));
    }
    let hex = bytes.iter().fold(String::new(), |mut hex, byte| {
        let _ = write!(hex, "{byte:02x}");
        hex
    });
    assert_eq!(hex, FLAGLESS_BEFORE_GIT_MODES);
    daemon.stop().await;
}
