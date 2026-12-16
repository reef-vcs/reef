//! Instruction webhooks through the daemon (R3.46, tests 30 to 46): a fake
//! runner in the process, plain HTTP on loopback and HTTPS by name with a
//! test CA, the outbound guard's resolver, the delivery table and the
//! status endpoint.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use std::fmt::Write as _;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair, PKCS_ECDSA_P256_SHA256};
use reef_api::v1::{
    self, ClaimInstructionRequest, CommentKind, CreateCommentRequest, CreateWorkspaceRequest,
    DeliveryChannel, EditFilesRequest, FileEdit, GetChangeRequest, GetCommentRequest, HelpInput,
    HelpReason, InstructionState, ListCommentsRequest, ProvenanceDeclaration, RemoteScope,
    TransitionChangeRequest, UpdateInstructionRequest, Workspace, edit_files_request, file_edit,
};
use reef_daemon::client::remote::{RemoteTarget, RemoteUrl, Token};
use reef_daemon::client::{Client, ClientError};
use reef_daemon::config::{Config, WebhookEntry};
use reef_daemon::db::WebhookDeliveryRow;
use reef_daemon::model::{RepoId, Timestamp};
use reef_daemon::testing::push::TestTransport;
use reef_daemon::testing::webhooks;
use reef_daemon::testing::{
    SyntheticRepo, TestDaemon, init_synthetic_repo, no_automatic_snapshots,
};
use reef_testing::synth::Preset;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tonic::Code;

const OWNER: &str = "webhook-test@example";
const SESSION: &str = "session-a";
const HARNESS: &str = "claude-code";
const OLD_SECRET: [u8; 32] = [7; 32];
const NEW_SECRET: [u8; 32] = [9; 32];

#[derive(Clone, Debug)]
struct Seen {
    method: String,
    path: String,
    host: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| panic!("{e}: {:?}", self.body))
    }
}

struct Runner {
    addr: SocketAddr,
    connections: AtomicUsize,
    status: AtomicU16,
    retry_after: AtomicU16,
    location: Mutex<Option<String>>,
    delay_ms: AtomicU16,
    body: Mutex<Vec<u8>>,
    seen: Mutex<Vec<Seen>>,
    roots: Option<Arc<rustls::ClientConfig>>,
    sni: Arc<Mutex<Vec<String>>>,
}

impl Runner {
    fn new(addr: SocketAddr) -> Runner {
        Runner {
            addr,
            connections: AtomicUsize::new(0),
            status: AtomicU16::new(200),
            retry_after: AtomicU16::new(0),
            location: Mutex::new(None),
            delay_ms: AtomicU16::new(0),
            body: Mutex::new(Vec::new()),
            seen: Mutex::new(Vec::new()),
            roots: None,
            sni: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/hook", self.addr.port())
    }

    fn https_url(&self) -> String {
        format!("https://runner.test:{}/hook", self.addr.port())
    }

    fn requests(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    fn count(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    fn connections(&self) -> usize {
        self.connections.load(Ordering::Relaxed)
    }

    fn set_status(&self, status: u16) {
        self.status.store(status, Ordering::Relaxed);
    }

    fn set_retry_after(&self, seconds: u16) {
        self.retry_after.store(seconds, Ordering::Relaxed);
    }

    fn set_location(&self, location: Option<&str>) {
        *self.location.lock().unwrap() = location.map(str::to_owned);
    }

    fn set_delay(&self, millis: u16) {
        self.delay_ms.store(millis, Ordering::Relaxed);
    }

    fn set_body(&self, body: impl Into<Vec<u8>>) {
        *self.body.lock().unwrap() = body.into();
    }

    async fn answer<S: AsyncRead + AsyncWrite + Unpin>(&self, mut stream: S, request: Seen) {
        self.seen.lock().unwrap().push(request);
        let delay = self.delay_ms.load(Ordering::Relaxed);
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(u64::from(delay))).await;
        }
        let status = self.status.load(Ordering::Relaxed);
        let retry = self.retry_after.load(Ordering::Relaxed);
        let location = self.location.lock().unwrap().clone();
        let body = self.body.lock().unwrap().clone();
        let mut head = format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\n", body.len());
        if retry > 0 {
            let _ = write!(head, "Retry-After: {retry}\r\n");
        }
        if let Some(location) = location {
            let _ = write!(head, "Location: {location}\r\n");
        }
        head.push_str("\r\n");
        let _ = stream.write_all(head.as_bytes()).await;
        let _ = stream.write_all(&body).await;
        let _ = stream.shutdown().await;
    }
}

async fn plain_runner() -> Arc<Runner> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let runner = Arc::new(Runner::new(addr));
    let mine = Arc::clone(&runner);
    tokio::spawn(async move {
        loop {
            let Ok((mut tcp, _)) = listener.accept().await else {
                break;
            };
            mine.connections.fetch_add(1, Ordering::Relaxed);
            let mine = Arc::clone(&mine);
            tokio::spawn(async move {
                let Some(request) = read_request(&mut tcp).await else {
                    return;
                };
                mine.answer(tcp, request).await;
            });
        }
    });
    runner
}

struct SniResolver {
    key: Arc<CertifiedKey>,
    sni: Arc<Mutex<Vec<String>>>,
}

impl std::fmt::Debug for SniResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SniResolver")
    }
}

impl ResolvesServerCert for SniResolver {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        if let Some(name) = hello.server_name() {
            self.sni.lock().unwrap().push(name.to_owned());
        }
        Some(Arc::clone(&self.key))
    }
}

async fn tls_runner(name: &str) -> Arc<Runner> {
    let ca_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let mut ca_params = CertificateParams::new(Vec::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = ca_params.self_signed(&ca_key).unwrap();
    let issuer = rcgen::Issuer::from_params(&ca_params, &ca_key);
    let leaf_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let leaf = CertificateParams::new(vec![name.to_owned()])
        .unwrap()
        .signed_by(&leaf_key, &issuer)
        .unwrap();
    let mut root_store = rustls::RootCertStore::empty();
    root_store.add(ca.der().clone()).unwrap();
    let roots = reef_client::http::config(root_store).unwrap();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let signer = provider
        .key_provider
        .load_private_key(PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
            leaf_key.serialize_der(),
        )))
        .unwrap();
    let certified = Arc::new(CertifiedKey::new(
        vec![CertificateDer::from(leaf.der().to_vec())],
        signer,
    ));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let sni = Arc::new(Mutex::new(Vec::new()));
    let tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(SniResolver {
            key: certified,
            sni: Arc::clone(&sni),
        }));
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
    let mut runner = Runner::new(addr);
    runner.roots = Some(roots);
    runner.sni = Arc::clone(&sni);
    let runner = Arc::new(runner);
    let mine = Arc::clone(&runner);
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                break;
            };
            mine.connections.fetch_add(1, Ordering::Relaxed);
            let acceptor = acceptor.clone();
            let mine = Arc::clone(&mine);
            tokio::spawn(async move {
                let Ok(mut stream) = acceptor.accept(tcp).await else {
                    return;
                };
                let Some(request) = read_request(&mut stream).await else {
                    return;
                };
                mine.answer(stream, request).await;
            });
        }
    });
    runner
}

async fn read_request<S: AsyncRead + Unpin>(stream: &mut S) -> Option<Seen> {
    let mut raw = Vec::new();
    let mut chunk = [0_u8; 4096];
    let head_end = loop {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        raw.extend_from_slice(&chunk[..read]);
        if let Some(at) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
            break at;
        }
        if raw.len() > 64 << 10 {
            return None;
        }
    };
    let head = String::from_utf8_lossy(&raw[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();
    let mut host = String::new();
    let mut headers = Vec::new();
    let mut length = 0;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_ascii_lowercase();
            let value = value.trim().to_owned();
            if name == "host" {
                host.clone_from(&value);
            }
            if name == "content-length" {
                length = value.parse().unwrap_or(0);
            }
            headers.push((name, value));
        }
    }
    let mut body = raw[head_end + 4..].to_vec();
    while body.len() < length {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    Some(Seen {
        method,
        path,
        host,
        headers,
        body,
    })
}

fn entry(name: &str, url: &str, secret: &Path) -> WebhookEntry {
    WebhookEntry {
        name: name.to_owned(),
        url: url.to_owned(),
        secret_file: secret.to_owned(),
        repos: Vec::new(),
        harnesses: Vec::new(),
        quote: false,
        delay: Duration::ZERO,
        allow_private: false,
    }
}

struct Secret {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

fn write_secret_at(path: &Path, secrets: &[&[u8]]) {
    let mut out = String::new();
    for secret in secrets {
        let _ = writeln!(out, "whsec_{}", STANDARD.encode(secret));
    }
    std::fs::write(path, out).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

fn secret(secrets: &[&[u8]]) -> Secret {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runner.secret");
    write_secret_at(&path, secrets);
    Secret { _dir: dir, path }
}

async fn daemon_with(configure: impl FnOnce(&mut Config)) -> (TestDaemon, SyntheticRepo) {
    let (daemon, repo) = TestDaemon::with_synthetic_repo_and(Preset::Small, |config| {
        no_automatic_snapshots(config);
        config.file.history.enabled = false;
        configure(config);
    })
    .await;
    daemon.handle.state().manager.scheduler().pause_watcher();
    (daemon, repo)
}

async fn one_entry(url: &str, secret: &Path) -> (TestDaemon, SyntheticRepo) {
    let entry = entry("runner", url, secret);
    daemon_with(move |config| config.file.webhooks.push(entry)).await
}

/// One entry that asks for quotes; its deliveries wait an hour so only
/// quote requests reach the runner in these tests.
async fn one_quote_entry(url: &str, secret: &Path) -> (TestDaemon, SyntheticRepo) {
    let mut entry = entry("runner", url, secret);
    entry.quote = true;
    entry.delay = Duration::from_hours(1);
    daemon_with(move |config| config.file.webhooks.push(entry)).await
}

const QUOTE_BODY: &str =
    r#"{"input_tokens":52000,"output_tokens":4000,"amount":"0.31","currency":"USD"}"#;

async fn until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while !ready() {
        assert!(tokio::time::Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn delivery(daemon: &TestDaemon, comment_id: &str) -> Option<WebhookDeliveryRow> {
    webhooks::deliveries(daemon.handle.state())
        .into_iter()
        .find(|row| row.comment_id == comment_id)
}

async fn wait_delivery(
    daemon: &TestDaemon,
    comment_id: &str,
    what: &str,
    ready: impl Fn(&WebhookDeliveryRow) -> bool,
) -> WebhookDeliveryRow {
    let state = daemon.handle.state();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(row) = delivery(daemon, comment_id)
            && ready(&row)
        {
            return row;
        }
        assert!(tokio::time::Instant::now() < deadline, "{what}");
        let _ = state;
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn verify(seen: &Seen, secret: &[u8]) -> bool {
    let id = seen.header("webhook-id").unwrap_or_default();
    let timestamp = seen.header("webhook-timestamp").unwrap_or_default();
    let Some(signature) = seen.header("webhook-signature") else {
        return false;
    };
    let signed = format!("{id}.{timestamp}.{}", String::from_utf8_lossy(&seen.body));
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret);
    let tag = ring::hmac::sign(&key, signed.as_bytes());
    let expected = format!("v1,{}", STANDARD.encode(tag.as_ref()));
    signature.split_whitespace().any(|entry| entry == expected)
}

fn is_webhook_id(id: &str) -> bool {
    id.len() == 36
        && id.starts_with("msg_")
        && id[4..]
            .chars()
            .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase())
}

async fn edit(
    client: &Client,
    repo: &str,
    target: edit_files_request::Target,
    files: &[(&str, &str)],
) -> v1::Change {
    client
        .edit_files(EditFilesRequest {
            repo: repo.to_owned(),
            target: Some(target),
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

async fn commit_on(client: &Client, repo: &str, on: &str, files: &[(&str, &str)]) -> v1::Change {
    edit(
        client,
        repo,
        edit_files_request::Target::NewOn(on.to_owned()),
        files,
    )
    .await
}

async fn main_at(repo: &SyntheticRepo, commit: &str) {
    let (root, commit) = (repo.root.clone(), commit.to_owned());
    tokio::task::spawn_blocking(move || set_main(&root, &commit))
        .await
        .unwrap();
}

fn set_main(root: &Path, commit: &str) {
    use jj_lib::backend::CommitId;
    use jj_lib::default_backend_factories::{
        default_backend_factories, default_working_copy_factories,
    };
    use jj_lib::op_store::RefTarget;
    use jj_lib::ref_name::RefName;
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
    let mut tx = repo.start_transaction();
    tx.repo_mut().set_local_bookmark_target(
        RefName::new("main"),
        RefTarget::normal(CommitId::try_from_hex(commit).unwrap()),
    );
    pollster::block_on(tx.commit("bookmark set")).unwrap();
}

async fn session_workspace(
    client: &Client,
    repo: &str,
    client_session: &str,
    harness: &str,
) -> Workspace {
    let workspace = client
        .create_workspace(CreateWorkspaceRequest {
            repo: repo.to_owned(),
            owner: OWNER.to_owned(),
            provenance: Some(ProvenanceDeclaration {
                client_session: Some(client_session.to_owned()),
                harness: Some(harness.to_owned()),
                model: Some("sonnet".to_owned()),
                ..ProvenanceDeclaration::default()
            }),
            ..CreateWorkspaceRequest::default()
        })
        .await
        .unwrap()
        .workspace
        .unwrap();
    std::fs::write(Path::new(&workspace.path).join("work.txt"), "work\n").unwrap();
    let snapshot = client
        .snapshot_workspace("", &workspace.id, "")
        .await
        .unwrap();
    assert!(snapshot.changed);
    workspace
}

async fn propose(client: &Client, repo: &str, workspace: &str, revision: &str) {
    client
        .transition_change(TransitionChangeRequest {
            repo: repo.to_owned(),
            workspace: workspace.to_owned(),
            revision: revision.to_owned(),
            to: v1::LifecycleState::Proposed.into(),
            ..TransitionChangeRequest::default()
        })
        .await
        .unwrap();
}

/// A base commit on `main`, then a workspace whose session declared
/// `client_session` and `harness`, proposed on it; returns the proposed
/// commit id.
async fn prepared(
    client: &Client,
    repo: &SyntheticRepo,
    client_session: &str,
    harness: &str,
) -> (Workspace, String) {
    let base = commit_on(client, &repo.id, "root()", &[("README.md", "base\n")]).await;
    main_at(repo, &base.commit_id).await;
    let workspace = session_workspace(client, &repo.id, client_session, harness).await;
    propose(client, &repo.id, &workspace.id, "@").await;
    let change = client
        .get_change(GetChangeRequest {
            repo: repo.id.clone(),
            workspace: workspace.id.clone(),
            revision: "@".into(),
            skip_snapshot: true,
            ..GetChangeRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap();
    (workspace, change.commit_id)
}

async fn add_instruction(client: &Client, repo: &str, revision: &str, text: &str) -> v1::Comment {
    client
        .create_comment(CreateCommentRequest {
            repo: repo.to_owned(),
            revision: revision.to_owned(),
            kind: CommentKind::Instruction.into(),
            text: text.to_owned(),
            ..CreateCommentRequest::default()
        })
        .await
        .unwrap()
        .comment
        .unwrap()
}

async fn confirm(client: &Client, repo: &str, id: &str) -> v1::Comment {
    client
        .update_instruction(UpdateInstructionRequest {
            repo: repo.to_owned(),
            id: id.to_owned(),
            to: InstructionState::Pending.into(),
            expected_state: InstructionState::AwaitingConfirmation.into(),
            ..UpdateInstructionRequest::default()
        })
        .await
        .unwrap()
        .comment
        .unwrap()
}

async fn instruction_on(
    client: &Client,
    repo: &SyntheticRepo,
    text: &str,
) -> (v1::Comment, Workspace, String) {
    let (workspace, commit) = prepared(client, repo, SESSION, HARNESS).await;
    let comment = add_instruction(client, &repo.id, &commit, text).await;
    (comment, workspace, commit)
}

fn reason_of(error: &ClientError) -> (Code, String) {
    match error {
        ClientError::Rpc { status, reason, .. } => (status.code(), reason.clone()),
        other => panic!("{other:?}"),
    }
}

// 30.
#[tokio::test(flavor = "multi_thread")]
async fn a_confirmed_instruction_is_pushed_once() {
    let runner = plain_runner().await;
    let secrets = secret(&[&OLD_SECRET]);
    let (daemon, repo) = one_entry(&runner.url(), &secrets.path).await;
    let client = &daemon.client;
    let (workspace, commit) = prepared(client, &repo, SESSION, HARNESS).await;
    let comment = add_instruction(client, &repo.id, &commit, "TEXT-MARKER rename the widget").await;

    // Unconfirmed: nothing is pushed.
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        runner.count(),
        0,
        "an unconfirmed instruction is not pushed"
    );
    assert!(delivery(&daemon, &comment.id).is_none());

    let confirmed = confirm(client, &repo.id, &comment.id).await;
    assert_eq!(
        confirmed.instruction.as_ref().unwrap().state(),
        InstructionState::Pending
    );
    wait_delivery(&daemon, &comment.id, "the delivery is sent", |row| {
        row.state == "sent"
    })
    .await;
    until("one request", || runner.count() == 1).await;
    let seen = &runner.requests()[0];
    assert_eq!(seen.method, "POST");
    assert_eq!(seen.path, "/hook");
    assert_eq!(seen.host, format!("127.0.0.1:{}", runner.addr.port()));
    assert_eq!(seen.header("content-type"), Some("application/json"));
    assert!(
        seen.header("user-agent")
            .is_some_and(|agent| agent.starts_with("reef/")),
        "{seen:?}"
    );
    let id = seen.header("webhook-id").unwrap();
    assert!(is_webhook_id(id), "{id}");
    let timestamp: i64 = seen.header("webhook-timestamp").unwrap().parse().unwrap();
    let now = Timestamp::now().0 / 1000;
    assert!((now - timestamp).abs() <= 5, "{now} vs {timestamp}");
    assert!(verify(seen, &OLD_SECRET), "signature");
    let body = seen.json();
    assert_eq!(body["type"], "instruction.pending");
    assert_eq!(body["data"]["instruction"]["id"], comment.id);
    let raw = String::from_utf8_lossy(&seen.body);
    assert!(!raw.contains("TEXT-MARKER"));
    assert!(!raw.contains("rename the widget"));
    let row = delivery(&daemon, &comment.id).unwrap();
    assert_eq!(row.id, id);
    assert_eq!(row.attempts, 1);
    assert_eq!(row.last_status, Some(200));
    // Still PENDING: only a claim moves it.
    let read = client
        .get_comment(GetCommentRequest {
            repo: repo.id.clone(),
            id: comment.id.clone(),
        })
        .await
        .unwrap()
        .comment
        .unwrap();
    assert_eq!(
        read.instruction.as_ref().unwrap().state(),
        InstructionState::Pending
    );
    let _ = workspace;
}

// 31.
#[tokio::test(flavor = "multi_thread")]
async fn the_runner_claims_by_id_once() {
    let runner = plain_runner().await;
    let secrets = secret(&[&OLD_SECRET]);
    let (daemon, repo) = one_entry(&runner.url(), &secrets.path).await;
    let client = &daemon.client;
    let (comment, _, _) = instruction_on(client, &repo, "do it").await;
    confirm(client, &repo.id, &comment.id).await;
    wait_delivery(&daemon, &comment.id, "sent", |row| row.state == "sent").await;
    until("the request", || runner.count() == 1).await;
    let body = runner.requests()[0].json();
    let claim = body["data"]["claim"].as_array().unwrap();
    assert_eq!(claim[0], "reef");
    assert_eq!(claim[1], "comment");
    assert_eq!(claim[2], "next");
    let session = body["data"]["target"]["client_session"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(session, SESSION);

    let claimed = client
        .claim_instruction(ClaimInstructionRequest {
            repo: repo.id.clone(),
            comment_id: comment.id.clone(),
            client_session: session.clone(),
            channel: DeliveryChannel::Webhook.into(),
            ..ClaimInstructionRequest::default()
        })
        .await
        .unwrap()
        .comment
        .unwrap();
    let instruction = claimed.instruction.as_ref().unwrap();
    assert_eq!(instruction.state(), InstructionState::Delivered);
    assert_eq!(instruction.channel(), DeliveryChannel::Webhook);
    assert!(!instruction.taken);

    let again = client
        .claim_instruction(ClaimInstructionRequest {
            repo: repo.id.clone(),
            comment_id: comment.id.clone(),
            client_session: session.clone(),
            channel: DeliveryChannel::Webhook.into(),
            ..ClaimInstructionRequest::default()
        })
        .await
        .unwrap();
    assert!(again.comment.is_none(), "the same claim again is empty");

    let error = client
        .claim_instruction(ClaimInstructionRequest {
            repo: repo.id.clone(),
            client_session: session,
            channel: DeliveryChannel::Webhook.into(),
            ..ClaimInstructionRequest::default()
        })
        .await
        .unwrap_err();
    assert_eq!(
        reason_of(&error),
        (Code::InvalidArgument, "CLAIM_ID_REQUIRED".into())
    );
}

// 32.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_that_claims_first_wins() {
    let runner = plain_runner().await;
    let secrets = secret(&[&OLD_SECRET]);
    let mut entry = entry("runner", &runner.url(), &secrets.path);
    entry.delay = Duration::from_hours(1);
    let (daemon, repo) = daemon_with(move |config| config.file.webhooks.push(entry)).await;
    let client = &daemon.client;
    let (comment, _, _) = instruction_on(client, &repo, "do it").await;
    confirm(client, &repo.id, &comment.id).await;
    let waiting = wait_delivery(&daemon, &comment.id, "waiting", |row| {
        row.state == "waiting"
    })
    .await;
    assert_eq!(waiting.attempts, 0);
    let claimed = client
        .claim_instruction(ClaimInstructionRequest {
            repo: repo.id.clone(),
            comment_id: comment.id.clone(),
            client_session: SESSION.into(),
            channel: DeliveryChannel::Hook.into(),
            ..ClaimInstructionRequest::default()
        })
        .await
        .unwrap()
        .comment
        .unwrap();
    assert_eq!(
        claimed.instruction.as_ref().unwrap().state(),
        InstructionState::Delivered
    );
    wait_delivery(&daemon, &comment.id, "skipped at once", |row| {
        row.state == "skipped"
    })
    .await;
    webhooks::make_due(daemon.handle.state());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(runner.count(), 0, "the runner saw no request");
}

// 33.
#[tokio::test(flavor = "multi_thread")]
async fn the_webhook_id_survives_a_restart() {
    let runner = plain_runner().await;
    runner.set_status(503);
    let secrets = secret(&[&OLD_SECRET]);
    let (daemon, repo) = one_entry(&runner.url(), &secrets.path).await;
    let client = &daemon.client;
    let (comment, _, _) = instruction_on(client, &repo, "do it").await;
    confirm(client, &repo.id, &comment.id).await;
    wait_delivery(&daemon, &comment.id, "first attempt", |row| {
        row.attempts == 1 && row.last_status == Some(503)
    })
    .await;
    until("first request", || runner.count() == 1).await;
    let first = runner.requests()[0].clone();
    let first_id = first.header("webhook-id").unwrap().to_owned();
    let first_timestamp: i64 = first.header("webhook-timestamp").unwrap().parse().unwrap();

    let stopped = daemon.stop_keeping().await;
    // Wait before the restart, so a due row at start cannot be tried
    // against the runner's old 503 before the status is changed, and the
    // attempt's header timestamp is later than the first one's.
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    runner.set_status(200);
    let daemon = stopped.start().await;
    webhooks::make_due(daemon.handle.state());
    wait_delivery(&daemon, &comment.id, "second attempt sent", |row| {
        row.state == "sent" && row.attempts == 2
    })
    .await;
    until("second request", || runner.count() == 2).await;
    let second = runner.requests()[1].clone();
    assert_eq!(second.header("webhook-id"), Some(first_id.as_str()));
    let second_timestamp: i64 = second.header("webhook-timestamp").unwrap().parse().unwrap();
    assert!(second_timestamp > first_timestamp);
    assert!(verify(&second, &OLD_SECRET));
    let row = delivery(&daemon, &comment.id).unwrap();
    assert_eq!(row.attempts, 2);
    assert_eq!(row.state, "sent");
}

// 34.
#[tokio::test(flavor = "multi_thread")]
async fn seven_attempts_then_pull() {
    let runner = plain_runner().await;
    runner.set_status(500);
    let secrets = secret(&[&OLD_SECRET]);
    let (daemon, repo) = one_entry(&runner.url(), &secrets.path).await;
    let client = &daemon.client;
    let (comment, _, _) = instruction_on(client, &repo, "do it").await;
    confirm(client, &repo.id, &comment.id).await;
    let row = wait_delivery(&daemon, &comment.id, "attempt 1", |row| row.attempts == 1).await;
    let webhook_id = row.id.clone();
    for attempt in 2..=7_u32 {
        // Keep marking the row due until the attempt starts: a wake while the
        // prior attempt is still in flight is overwritten by its finish.
        until("the next attempt", || {
            if delivery(&daemon, &comment.id).is_some_and(|row| row.attempts == attempt) {
                return true;
            }
            webhooks::make_due(daemon.handle.state());
            false
        })
        .await;
    }
    until("seven requests", || runner.count() == 7).await;
    let row = wait_delivery(&daemon, &comment.id, "gave up", |row| {
        row.state == "gave_up"
    })
    .await;
    assert_eq!(row.last_status, Some(500));
    assert_eq!(row.attempts, 7);
    assert!(
        runner
            .requests()
            .iter()
            .all(|seen| { seen.header("webhook-id") == Some(webhook_id.as_str()) })
    );
    webhooks::make_due(daemon.handle.state());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(runner.count(), 7, "an eighth attempt sends nothing");
    // Pull still takes it.
    let claimed = client
        .claim_instruction(ClaimInstructionRequest {
            repo: repo.id.clone(),
            comment_id: comment.id.clone(),
            client_session: SESSION.into(),
            channel: DeliveryChannel::Cli.into(),
            ..ClaimInstructionRequest::default()
        })
        .await
        .unwrap()
        .comment
        .unwrap();
    assert_eq!(
        claimed.instruction.as_ref().unwrap().channel(),
        DeliveryChannel::Cli
    );
}

// 35.
#[tokio::test(flavor = "multi_thread")]
async fn statuses_mean_one_thing_for_runners() {
    let runner = plain_runner().await;
    let secrets = secret(&[&OLD_SECRET]);
    let (daemon, repo) = one_entry(&runner.url(), &secrets.path).await;
    let client = &daemon.client;

    // 202: sent.
    runner.set_status(202);
    let (comment, _, _) = instruction_on(client, &repo, "202").await;
    confirm(client, &repo.id, &comment.id).await;
    wait_delivery(&daemon, &comment.id, "202 sent", |row| {
        row.state == "sent" && row.last_status == Some(202)
    })
    .await;

    // 410: gave up after one attempt.
    runner.set_status(410);
    let (comment, _, _) = instruction_on(client, &repo, "410").await;
    confirm(client, &repo.id, &comment.id).await;
    let row = wait_delivery(&daemon, &comment.id, "410 gave up", |row| {
        row.state == "gave_up"
    })
    .await;
    assert_eq!(row.attempts, 1);
    assert_eq!(row.last_status, Some(410));

    // 429 with Retry-After: 90 schedules at least 90 s out.
    runner.set_status(429);
    runner.set_retry_after(90);
    let before = Timestamp::now();
    let (comment, _, _) = instruction_on(client, &repo, "429").await;
    confirm(client, &repo.id, &comment.id).await;
    let row = wait_delivery(&daemon, &comment.id, "429 waits", |row| {
        row.attempts == 1 && row.last_status == Some(429)
    })
    .await;
    assert!(
        row.next_attempt_at.unwrap().0 >= before.0 + 90_000,
        "next at {:?}, before {before:?}",
        row.next_attempt_at
    );
    runner.set_retry_after(0);

    // 404 is retried.
    runner.set_status(404);
    let (comment, _, _) = instruction_on(client, &repo, "404").await;
    confirm(client, &repo.id, &comment.id).await;
    wait_delivery(&daemon, &comment.id, "404 waiting", |row| {
        row.state == "waiting" && row.last_status == Some(404)
    })
    .await;
    webhooks::make_due(daemon.handle.state());
    wait_delivery(&daemon, &comment.id, "404 retried", |row| row.attempts == 2).await;

    // 301 with a Location is a failure and is not followed.
    let second = plain_runner().await;
    runner.set_location(Some(&format!(
        "http://127.0.0.1:{}/elsewhere",
        second.addr.port()
    )));
    runner.set_status(301);
    let (comment, _, _) = instruction_on(client, &repo, "301").await;
    confirm(client, &repo.id, &comment.id).await;
    let row = wait_delivery(&daemon, &comment.id, "301 waiting", |row| {
        row.state == "waiting" && row.last_status == Some(301)
    })
    .await;
    assert_ne!(row.state, "sent");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(second.connections(), 0, "the redirect was not followed");
    assert_eq!(second.count(), 0);
}

// 36.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_instruction_is_not_sent() {
    let runner = plain_runner().await;
    let secrets = secret(&[&OLD_SECRET]);
    let mut entry = entry("runner", &runner.url(), &secrets.path);
    entry.delay = Duration::from_hours(1);
    let (daemon, repo) = daemon_with(move |config| config.file.webhooks.push(entry)).await;
    let client = &daemon.client;
    let (comment, _, _) = instruction_on(client, &repo, "cancel me").await;
    confirm(client, &repo.id, &comment.id).await;
    wait_delivery(&daemon, &comment.id, "waiting", |row| {
        row.state == "waiting"
    })
    .await;
    client
        .update_instruction(UpdateInstructionRequest {
            repo: repo.id.clone(),
            id: comment.id.clone(),
            to: InstructionState::Cancelled.into(),
            summary: "not needed".into(),
            ..UpdateInstructionRequest::default()
        })
        .await
        .unwrap();
    let row = wait_delivery(&daemon, &comment.id, "skipped", |row| {
        row.state == "skipped"
    })
    .await;
    assert!(
        row.last_error
            .as_deref()
            .is_some_and(|why| why.contains("cancelled")),
        "{row:?}"
    );
    webhooks::make_due(daemon.handle.state());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(runner.count(), 0);
}

// 37.
#[tokio::test(flavor = "multi_thread")]
async fn answers_are_pushed_to_the_asker() {
    let runner = plain_runner().await;
    let secrets = secret(&[&OLD_SECRET]);
    let (daemon, repo) = one_entry(&runner.url(), &secrets.path).await;
    let client = &daemon.client;
    let (workspace, commit) = prepared(client, &repo, "proposer", HARNESS).await;
    let asked = client
        .create_comment(CreateCommentRequest {
            repo: repo.id.clone(),
            workspace: workspace.id.clone(),
            revision: commit.clone(),
            kind: CommentKind::HelpRequest.into(),
            text: "Which format?".into(),
            help: Some(HelpInput {
                reason: HelpReason::Decision.into(),
                tried: "read docs".into(),
                question: "TOML or YAML?".into(),
                conflict: String::new(),
                while_blocked: false,
            }),
            client_session: "asker-session".into(),
            ..CreateCommentRequest::default()
        })
        .await
        .unwrap()
        .comment
        .unwrap();
    let answer = client
        .create_comment(CreateCommentRequest {
            repo: repo.id.clone(),
            revision: commit.clone(),
            reply_to: asked.id.clone(),
            kind: CommentKind::Instruction.into(),
            text: "Use TOML.".into(),
            ..CreateCommentRequest::default()
        })
        .await
        .unwrap()
        .comment
        .unwrap();
    wait_delivery(&daemon, &answer.id, "answer sent", |row| {
        row.state == "sent"
    })
    .await;
    until("the request", || runner.count() == 1).await;
    let body = runner.requests()[0].json();
    assert_eq!(body["data"]["instruction"]["id"], answer.id);
    assert_eq!(body["data"]["instruction"]["reply_to"], asked.id);
    assert_eq!(body["data"]["target"]["source"], "help_request");
}

// 38.
#[tokio::test(flavor = "multi_thread")]
async fn the_first_matching_entry_wins() {
    let a = plain_runner().await;
    let b = plain_runner().await;
    let c = plain_runner().await;
    let secrets = secret(&[&OLD_SECRET]);
    let entry_a = {
        let mut entry = entry("a", &a.url(), &secrets.path);
        entry.harnesses = vec!["codex".to_owned()];
        entry
    };
    let entry_c = entry("c", &c.url(), &secrets.path);
    let (daemon, repo) = daemon_with(move |config| {
        config.file.webhooks.push(entry_a);
        config.file.webhooks.push(entry_c);
    })
    .await;
    // Add `b` with the repository's id: the id is only known now.
    let mut config = daemon.config.clone();
    let mut entry_b = entry("b", &b.url(), &secrets.path);
    entry_b.repos = vec![repo.id.clone()];
    config.file.webhooks.insert(1, entry_b);
    let stopped = daemon.stop_keeping().await;
    let mut stopped = stopped;
    stopped.config = config;
    let daemon = stopped.start().await;
    let client = &daemon.client;

    // claude-code in this repository: b matches (a's harness is codex).
    let (comment, _, _) = instruction_on(client, &repo, "for b").await;
    confirm(client, &repo.id, &comment.id).await;
    wait_delivery(&daemon, &comment.id, "b sent", |row| row.state == "sent").await;
    until("b called", || b.count() == 1).await;
    assert_eq!(b.requests()[0].json()["data"]["endpoint"], "b");
    assert_eq!(a.count(), 0);
    assert_eq!(c.count(), 0);

    // codex in this repository: a comes first and wins.
    let base = commit_on(client, &repo.id, "root()", &[("README.md", "base\n")]).await;
    main_at(&repo, &base.commit_id).await;
    let workspace = session_workspace(client, &repo.id, "codex-session", "codex").await;
    propose(client, &repo.id, &workspace.id, "@").await;
    let change = client
        .get_change(GetChangeRequest {
            repo: repo.id.clone(),
            workspace: workspace.id.clone(),
            revision: "@".into(),
            skip_snapshot: true,
            ..GetChangeRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap();
    let codex_comment = add_instruction(client, &repo.id, &change.commit_id, "for a").await;
    confirm(client, &repo.id, &codex_comment.id).await;
    wait_delivery(&daemon, &codex_comment.id, "a sent", |row| {
        row.state == "sent"
    })
    .await;
    until("a called", || a.count() == 1).await;
    assert_eq!(a.requests()[0].json()["data"]["endpoint"], "a");
    assert_eq!(b.count(), 1);
    assert_eq!(c.count(), 0);

    // Another repository: c, the catch-all.
    let second_root = daemon.tmp.path().join("repo2");
    let at = second_root.clone();
    tokio::task::spawn_blocking(move || init_synthetic_repo(&at, Preset::Small))
        .await
        .unwrap();
    let registered = client
        .register_repository(&second_root, v1::IfNotJj::Fail)
        .await
        .unwrap();
    let second_repo = SyntheticRepo {
        root: std::fs::canonicalize(&second_root).unwrap(),
        id: registered.repository.unwrap().id,
    };
    let (_, commit2) = prepared(client, &second_repo, SESSION, HARNESS).await;
    let other = add_instruction(client, &second_repo.id, &commit2, "for c").await;
    confirm(client, &second_repo.id, &other.id).await;
    wait_delivery(&daemon, &other.id, "c sent", |row| row.state == "sent").await;
    until("c called", || c.count() == 1).await;
    assert_eq!(c.requests()[0].json()["data"]["endpoint"], "c");
    assert_eq!(a.count(), 1);
    assert_eq!(b.count(), 1);
}

// 39.
#[tokio::test(flavor = "multi_thread")]
async fn no_entry_no_delivery() {
    let (daemon, repo) = daemon_with(|_| {}).await;
    let client = &daemon.client;
    let (comment, _, _) = instruction_on(client, &repo, "no runner").await;
    confirm(client, &repo.id, &comment.id).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(webhooks::deliveries(daemon.handle.state()).len(), 0);
    assert_eq!(webhooks::passes(daemon.handle.state()), 0);
}

// 40.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_address_opens_no_connection() {
    let runner = tls_runner("runner.test").await;
    let secrets = secret(&[&OLD_SECRET]);
    let (daemon, repo) = one_entry(&runner.https_url(), &secrets.path).await;
    let state = daemon.handle.state();
    webhooks::set_transport(
        state,
        TestTransport {
            resolver: Arc::new(|_| vec!["10.0.0.5".parse().unwrap()]),
            roots: Arc::clone(runner.roots.as_ref().unwrap()),
            allow_private: false,
            port: runner.addr.port(),
        },
    );
    let client = &daemon.client;
    let (_workspace, commit) = prepared(client, &repo, SESSION, HARNESS).await;
    let comment = add_instruction(client, &repo.id, &commit, "refused").await;
    confirm(client, &repo.id, &comment.id).await;
    let row = wait_delivery(&daemon, &comment.id, "refused", |row| {
        row.attempts == 1 && row.last_error.is_some()
    })
    .await;
    assert_eq!(
        row.last_error.as_deref(),
        Some("the URL was refused (private)")
    );
    assert_eq!(runner.connections(), 0);
}

// 41.
#[tokio::test(flavor = "multi_thread")]
async fn https_runners_are_reached_by_name() {
    let runner = tls_runner("runner.test").await;
    let secrets = secret(&[&OLD_SECRET]);
    let (daemon, repo) = one_entry(&runner.https_url(), &secrets.path).await;
    let state = daemon.handle.state();
    webhooks::set_transport(
        state,
        TestTransport {
            resolver: Arc::new(|_| vec!["127.0.0.1".parse().unwrap()]),
            roots: Arc::clone(runner.roots.as_ref().unwrap()),
            allow_private: true,
            port: runner.addr.port(),
        },
    );
    let client = &daemon.client;
    let (_workspace, commit) = prepared(client, &repo, SESSION, HARNESS).await;
    let comment = add_instruction(client, &repo.id, &commit, "over tls").await;
    confirm(client, &repo.id, &comment.id).await;
    wait_delivery(&daemon, &comment.id, "tls sent", |row| row.state == "sent").await;
    until("the request", || runner.count() == 1).await;
    assert_eq!(runner.requests()[0].path, "/hook");
    assert!(verify(&runner.requests()[0], &OLD_SECRET));
    assert!(
        runner
            .sni
            .lock()
            .unwrap()
            .iter()
            .any(|name| name == "runner.test"),
        "SNI: {:?}",
        runner.sni.lock().unwrap()
    );
}

// 42.
#[tokio::test(flavor = "multi_thread")]
async fn a_rotated_secret_signs_twice_without_a_restart() {
    let runner = plain_runner().await;
    runner.set_status(503);
    let secrets = secret(&[&OLD_SECRET]);
    let (daemon, repo) = one_entry(&runner.url(), &secrets.path).await;
    let client = &daemon.client;
    let (comment, _, _) = instruction_on(client, &repo, "rotated").await;
    confirm(client, &repo.id, &comment.id).await;
    wait_delivery(&daemon, &comment.id, "first attempt", |row| {
        row.attempts == 1 && row.last_status == Some(503)
    })
    .await;
    until("first request", || runner.count() == 1).await;
    write_secret_at(&secrets.path, &[&NEW_SECRET, &OLD_SECRET]);
    runner.set_status(200);
    webhooks::make_due(daemon.handle.state());
    wait_delivery(&daemon, &comment.id, "second attempt", |row| {
        row.state == "sent" && row.attempts == 2
    })
    .await;
    until("second request", || runner.count() == 2).await;
    let seen = &runner.requests()[1];
    let signatures = seen.header("webhook-signature").unwrap();
    let entries: Vec<&str> = signatures.split_whitespace().collect();
    assert_eq!(entries.len(), 2, "{signatures}");
    let id = seen.header("webhook-id").unwrap();
    let timestamp = seen.header("webhook-timestamp").unwrap();
    let signed = format!("{id}.{timestamp}.{}", String::from_utf8_lossy(&seen.body));
    let expected = |secret: &[u8]| {
        let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret);
        let tag = ring::hmac::sign(&key, signed.as_bytes());
        format!("v1,{}", STANDARD.encode(tag.as_ref()))
    };
    assert_eq!(entries[0], expected(&NEW_SECRET));
    assert_eq!(entries[1], expected(&OLD_SECRET));
}

// 43.
#[tokio::test(flavor = "multi_thread")]
async fn a_bad_secret_file_is_an_attempt_that_failed() {
    let runner = plain_runner().await;
    let secrets = secret(&[&OLD_SECRET]);
    std::fs::set_permissions(&secrets.path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let (daemon, repo) = one_entry(&runner.url(), &secrets.path).await;
    let client = &daemon.client;
    let (comment, _, _) = instruction_on(client, &repo, "bad secret").await;
    confirm(client, &repo.id, &comment.id).await;
    let row = wait_delivery(&daemon, &comment.id, "failed attempt", |row| {
        row.attempts == 1 && row.last_error.is_some()
    })
    .await;
    assert!(
        row.last_error
            .as_deref()
            .is_some_and(|error| error.contains("readable by others")),
        "{row:?}"
    );
    assert_eq!(row.state, "waiting");
    assert!(row.next_attempt_at.is_some());
    assert_eq!(runner.count(), 0);
}

fn instruction_row(
    repo: RepoId,
    id: &str,
    confirmed_at: Timestamp,
) -> (
    reef_daemon::db::CommentRow,
    reef_daemon::db::CommentEventRow,
) {
    use reef_daemon::db::{CommentEventRow, CommentRow, InstructionColumns};
    let comment = CommentRow {
        repo_id: repo,
        id: id.to_owned(),
        committed: false,
        change_id: "7f0c0000000000000000000000000001".to_owned(),
        round: 1,
        commit_id: "7f0c0000000000000000000000000001".to_owned(),
        path: None,
        side: None,
        start_line: None,
        end_line: None,
        reply_to: None,
        kind: "instruction".to_owned(),
        text: "written through the database".to_owned(),
        text_sha256: "00".repeat(32),
        agent: None,
        actor: "human".to_owned(),
        identity_id: None,
        identity_name: Some("alice".to_owned()),
        session_id: None,
        remote_token: None,
        remote_token_name: None,
        created_at: confirmed_at,
        operation_id: None,
        operation_collected: false,
        recorded_at: None,
        instruction: Some(InstructionColumns {
            state: "pending".to_owned(),
            cause: "request".to_owned(),
            estimate: "{}".to_owned(),
            estimate_digest: String::new(),
            target_source: "none".to_owned(),
            confirmed_at: Some(confirmed_at),
            ..InstructionColumns::default()
        }),
        help: None,
        updated_at: confirmed_at,
        web_session: None,
    };
    let event = CommentEventRow {
        repo_id: repo,
        id: format!("cev_{}", &id[4..]),
        comment_id: id.to_owned(),
        change_id: "7f0c0000000000000000000000000001".to_owned(),
        event: "instruct".to_owned(),
        to_state: Some("pending".to_owned()),
        cause: "request".to_owned(),
        actor: "human".to_owned(),
        ..CommentEventRow::blank(repo)
    };
    (comment, event)
}

// 44.
#[tokio::test(flavor = "multi_thread")]
async fn the_reconcile_pushes_only_the_last_hour() {
    let runner = plain_runner().await;
    let secrets = secret(&[&OLD_SECRET]);
    let (daemon, repo) = one_entry(&runner.url(), &secrets.path).await;
    let repo_id: RepoId = repo.id.parse().unwrap();
    let now = Timestamp::now();
    let recent_at = Timestamp(now.0 - 30 * 60 * 1000);
    let old_at = Timestamp(now.0 - 2 * 60 * 60 * 1000);
    let recent_id = "cmt_00000000000000a1";
    let old_id = "cmt_00000000000000a2";
    for (id, at) in [(recent_id, recent_at), (old_id, old_at)] {
        let (comment, event) = instruction_row(repo_id, id, at);
        let db = &daemon.handle.state().db;
        db.insert_pending_comment(&comment, &event).unwrap();
        db.commit_comment_event(repo_id, &event.id, "op_test", at)
            .unwrap();
    }

    let stopped = daemon.stop_keeping().await;
    let daemon = stopped.start().await;
    wait_delivery(&daemon, recent_id, "recent pushed", |row| {
        row.state == "sent"
    })
    .await;
    until("one request", || runner.count() == 1).await;
    let body = runner.requests()[0].json();
    assert_eq!(body["data"]["instruction"]["id"], recent_id);
    assert!(
        delivery(&daemon, old_id).is_none(),
        "the older instruction is not pushed"
    );
}

// 45.
#[tokio::test(flavor = "multi_thread")]
async fn an_idle_sender_costs_nothing() {
    let runner = plain_runner().await;
    let secrets = secret(&[&OLD_SECRET]);
    let (daemon, _repo) = one_entry(&runner.url(), &secrets.path).await;
    let state = daemon.handle.state();
    let passes = webhooks::passes(state);
    assert!(passes >= 1);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(webhooks::passes(state), passes);
    assert_eq!(runner.count(), 0);
}

async fn remote_reader(daemon: &TestDaemon) -> Client {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let addr = loop {
        if let Some(addr) = daemon.handle.state().remote.bound_addr() {
            break addr;
        }
        assert!(tokio::time::Instant::now() < deadline, "remote never bound");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let status = daemon.client.daemon_status(true).await.unwrap();
    let fingerprint = status.remote.unwrap().certificate.unwrap().fingerprint;
    let created = daemon
        .client
        .create_remote_token_for(
            "reader",
            RemoteScope::Read,
            Some(Duration::from_hours(1)),
            "",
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

// 46.
#[tokio::test(flavor = "multi_thread")]
async fn daemon_status_lists_endpoints_on_the_socket_only() {
    let runner = plain_runner().await;
    let secrets = secret(&[&OLD_SECRET]);
    let mut entry = entry("runner", &runner.url(), &secrets.path);
    entry.quote = true;
    let (daemon, repo) = daemon_with(move |config| {
        config.file.remote.enabled = true;
        "127.0.0.1:0".clone_into(&mut config.file.remote.listen);
        config.file.remote.names = vec!["localhost".to_owned()];
        config.file.webhooks.push(entry);
    })
    .await;
    let client = &daemon.client;
    let (comment, _, _) = instruction_on(client, &repo, "status").await;
    confirm(client, &repo.id, &comment.id).await;
    wait_delivery(&daemon, &comment.id, "sent", |row| row.state == "sent").await;
    let status = client.daemon_status(true).await.unwrap();
    assert_eq!(status.webhooks.len(), 1);
    let endpoint = &status.webhooks[0];
    assert_eq!(endpoint.name, "runner");
    assert_eq!(
        endpoint.address,
        format!("http://127.0.0.1:{}", runner.addr.port())
    );
    assert!(!endpoint.address.contains("/hook"));
    assert_eq!(endpoint.waiting, 0);
    assert_eq!(endpoint.last_status, 200);
    assert!(endpoint.last_attempt_at.is_some());
    assert!(endpoint.quote);

    let reader = remote_reader(&daemon).await;
    let remote = reader.daemon_status(true).await.unwrap();
    assert!(remote.webhooks.is_empty(), "{:?}", remote.webhooks);
    // A read token can still read comments, and they carry the delivery.
    let listed = reader
        .list_comments(
            ListCommentsRequest {
                repo: repo.id.clone(),
                ..ListCommentsRequest::default()
            },
            0,
        )
        .await
        .unwrap();
    let found = listed
        .items
        .iter()
        .find(|item| item.id == comment.id)
        .unwrap();
    assert_eq!(
        found
            .instruction
            .as_ref()
            .unwrap()
            .webhook
            .as_ref()
            .unwrap()
            .state(),
        v1::WebhookState::Sent
    );
}

// 47.
#[tokio::test(flavor = "multi_thread")]
async fn start_gives_up_deliveries_for_a_removed_endpoint_with_no_entries() {
    let (daemon, repo) = daemon_with(|_| {}).await;
    let repo_id: RepoId = repo.id.parse().unwrap();
    let later = Timestamp(Timestamp::now().0 + 60 * 60 * 1000);
    daemon
        .handle
        .state()
        .db
        .insert_webhook_delivery(
            repo_id,
            "cmt_00000000000000b1",
            "removed",
            &format!("msg_{:032x}", 0xb1_u8),
            later,
            Timestamp::now(),
        )
        .unwrap();
    let daemon = daemon.stop_keeping().await.start().await;
    let row = delivery(&daemon, "cmt_00000000000000b1").expect("the waiting row");
    assert_eq!(row.state, "gave_up");
    assert_eq!(row.next_attempt_at, None);
    assert_eq!(
        row.last_error.as_deref(),
        Some("the endpoint `removed` is no longer in config.toml")
    );
    assert_eq!(
        webhooks::passes(daemon.handle.state()),
        0,
        "no entry starts no task"
    );
}

// 48.
#[tokio::test(flavor = "multi_thread")]
async fn start_gives_up_deliveries_for_a_removed_endpoint_while_another_remains() {
    let runner = plain_runner().await;
    let secrets = secret(&[&OLD_SECRET]);
    let (daemon, repo) = one_entry(&runner.url(), &secrets.path).await;
    let repo_id: RepoId = repo.id.parse().unwrap();
    let now = Timestamp::now();
    let later = Timestamp(now.0 + 60 * 60 * 1000);
    for (comment, endpoint, n) in [
        ("cmt_00000000000000b2", "removed", 0xb2_u8),
        ("cmt_00000000000000b3", "runner", 0xb3),
    ] {
        daemon
            .handle
            .state()
            .db
            .insert_webhook_delivery(
                repo_id,
                comment,
                endpoint,
                &format!("msg_{n:032x}"),
                later,
                now,
            )
            .unwrap();
    }
    let daemon = daemon.restart().await;
    let removed = delivery(&daemon, "cmt_00000000000000b2").expect("removed row");
    assert_eq!(removed.state, "gave_up");
    assert_eq!(
        removed.last_error.as_deref(),
        Some("the endpoint `removed` is no longer in config.toml")
    );
    let kept = delivery(&daemon, "cmt_00000000000000b3").expect("kept row");
    assert_eq!(kept.state, "waiting");
    assert_eq!(kept.next_attempt_at, Some(later));
    assert_eq!(runner.count(), 0);
}

// 61.
#[tokio::test(flavor = "multi_thread")]
async fn a_quote_fills_the_estimate() {
    let runner = plain_runner().await;
    runner.set_body(QUOTE_BODY);
    let secrets = secret(&[&OLD_SECRET]);
    let (daemon, repo) = one_quote_entry(&runner.url(), &secrets.path).await;
    let client = &daemon.client;
    let (_workspace, commit) = prepared(client, &repo, SESSION, HARNESS).await;
    let comment = add_instruction(client, &repo.id, &commit, "TEXT-MARKER quoted").await;
    let instruction = comment.instruction.as_ref().unwrap();
    let estimate = instruction.estimate.as_ref().unwrap();
    let reported = estimate.reported.as_ref().expect("a quote");
    assert_eq!(reported.input_tokens, 52000);
    assert_eq!(reported.output_tokens, 4000);
    assert_eq!(reported.amount, "0.31");
    assert_eq!(reported.currency, "USD");
    assert_eq!(reported.source, "webhook:runner");
    assert!(
        !estimate
            .unknown
            .iter()
            .any(|line| line == reef_daemon::comments::TOKENS_UNKNOWN),
        "{:?}",
        estimate.unknown
    );

    let stored = client
        .get_comment(GetCommentRequest {
            repo: repo.id.clone(),
            id: comment.id.clone(),
        })
        .await
        .unwrap()
        .comment
        .unwrap();
    let stored_estimate = stored
        .instruction
        .as_ref()
        .unwrap()
        .estimate
        .as_ref()
        .unwrap();
    assert_eq!(stored_estimate.digest, estimate.digest);
    assert_eq!(stored_estimate.reported.as_ref(), Some(reported));

    assert_eq!(runner.count(), 1);
    let seen = &runner.requests()[0];
    assert_eq!(seen.method, "POST");
    assert_eq!(seen.path, "/hook");
    assert_eq!(seen.header("content-type"), Some("application/json"));
    assert!(
        seen.header("user-agent")
            .is_some_and(|agent| agent.starts_with("reef/")),
        "{seen:?}"
    );
    let id = seen.header("webhook-id").unwrap();
    assert!(is_webhook_id(id), "{id}");
    let timestamp: i64 = seen.header("webhook-timestamp").unwrap().parse().unwrap();
    let now = Timestamp::now().0 / 1000;
    assert!((now - timestamp).abs() <= 5, "{now} vs {timestamp}");
    assert!(verify(seen, &OLD_SECRET), "signature");
    let body = seen.json();
    assert_eq!(body["type"], "instruction.quote");
    assert_eq!(body["data"]["instruction"]["id"], comment.id);
    assert!(body["data"].get("claim").is_none(), "{body}");
    assert!(
        !String::from_utf8_lossy(&seen.body).contains("TEXT-MARKER"),
        "the quote carries no text"
    );
}

// 62.
#[tokio::test(flavor = "multi_thread")]
async fn a_bad_or_slow_quote_is_no_quote() {
    let runner = plain_runner().await;
    let secrets = secret(&[&OLD_SECRET]);
    let (daemon, repo) = one_quote_entry(&runner.url(), &secrets.path).await;
    let client = &daemon.client;

    // A 503.
    runner.set_status(503);
    let (_, commit) = prepared(client, &repo, SESSION, HARNESS).await;
    let comment = add_instruction(client, &repo.id, &commit, "503").await;
    let estimate = comment
        .instruction
        .as_ref()
        .unwrap()
        .estimate
        .as_ref()
        .unwrap();
    assert!(estimate.reported.is_none());
    assert!(
        estimate
            .unknown
            .iter()
            .any(|line| line == "the runner runner gave no quote: status 503"),
        "{:?}",
        estimate.unknown
    );

    // A 2xx that is not a quote.
    runner.set_status(200);
    runner.set_body(r#"{"answer":"later"}"#);
    let (_, commit) = prepared(client, &repo, SESSION, HARNESS).await;
    let comment = add_instruction(client, &repo.id, &commit, "not a quote").await;
    let estimate = comment
        .instruction
        .as_ref()
        .unwrap()
        .estimate
        .as_ref()
        .unwrap();
    assert!(estimate.reported.is_none());
    assert!(
        estimate
            .unknown
            .iter()
            .any(|line| line == "the runner runner gave no quote: the answer is not a quote"),
        "{:?}",
        estimate.unknown
    );

    // An answer held past the 5 s timeout.
    runner.set_body(QUOTE_BODY);
    runner.set_delay(6_000);
    let (_, commit) = prepared(client, &repo, SESSION, HARNESS).await;
    let started = std::time::Instant::now();
    let comment = add_instruction(client, &repo.id, &commit, "slow").await;
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(6),
        "the slow quote took {elapsed:?}"
    );
    runner.set_delay(0);
    let estimate = comment
        .instruction
        .as_ref()
        .unwrap()
        .estimate
        .as_ref()
        .unwrap();
    assert!(estimate.reported.is_none());
    assert!(
        estimate
            .unknown
            .iter()
            .any(|line| line == "the runner runner gave no quote: no answer within 5 s"),
        "{:?}",
        estimate.unknown
    );
}

// 63.
#[tokio::test(flavor = "multi_thread")]
async fn a_quote_never_holds_the_comment_lock() {
    let runner = plain_runner().await;
    let secrets = secret(&[&OLD_SECRET]);
    let (daemon, repo) = one_quote_entry(&runner.url(), &secrets.path).await;
    let client = &daemon.client;

    let (_, commit) = prepared(client, &repo, SESSION, HARNESS).await;
    let first = add_instruction(client, &repo.id, &commit, "claim me").await;
    confirm(client, &repo.id, &first.id).await;

    runner.set_delay(4_000);
    runner.set_body(QUOTE_BODY);
    let before = runner.count();
    let (_, commit) = prepared(client, &repo, SESSION, HARNESS).await;
    let creating = {
        let client = client.clone();
        let repo_id = repo.id.clone();
        let commit = commit.clone();
        tokio::spawn(async move {
            client
                .create_comment(CreateCommentRequest {
                    repo: repo_id,
                    revision: commit,
                    kind: CommentKind::Instruction.into(),
                    text: "held quote".into(),
                    ..CreateCommentRequest::default()
                })
                .await
                .unwrap()
        })
    };
    until("the quote request", || runner.count() == before + 1).await;
    let started = std::time::Instant::now();
    let claimed = client
        .claim_instruction(ClaimInstructionRequest {
            repo: repo.id.clone(),
            comment_id: first.id.clone(),
            client_session: SESSION.into(),
            channel: DeliveryChannel::Cli.into(),
            ..ClaimInstructionRequest::default()
        })
        .await
        .unwrap()
        .comment
        .unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(1),
        "a claim waited {elapsed:?} for another instruction's quote"
    );
    assert_eq!(
        claimed.instruction.as_ref().unwrap().state(),
        InstructionState::Delivered
    );
    let response = creating.await.unwrap();
    assert_eq!(
        response
            .comment
            .unwrap()
            .instruction
            .unwrap()
            .estimate
            .unwrap()
            .reported
            .unwrap()
            .input_tokens,
        52000
    );
    runner.set_delay(0);
}

// 64.
#[tokio::test(flavor = "multi_thread")]
async fn no_quote_without_a_person_to_read_it() {
    let runner = plain_runner().await;
    runner.set_body(QUOTE_BODY);
    let secrets = secret(&[&OLD_SECRET]);
    let (daemon, repo) = one_quote_entry(&runner.url(), &secrets.path).await;
    let client = &daemon.client;

    // A one-call confirm within ceilings is written pending.
    let (_, commit) = prepared(client, &repo, SESSION, HARNESS).await;
    let confirmed = client
        .create_comment(CreateCommentRequest {
            repo: repo.id.clone(),
            revision: commit.clone(),
            kind: CommentKind::Instruction.into(),
            text: "one call".into(),
            confirm: true,
            ceilings: Some(v1::InstructionCeilings {
                max_check_wall_ms: 1_000,
                max_agent_wall_ms: 0,
                allow_unknown: true,
            }),
            ..CreateCommentRequest::default()
        })
        .await
        .unwrap()
        .comment
        .unwrap();
    let instruction = confirmed.instruction.as_ref().unwrap();
    assert_eq!(instruction.state(), InstructionState::Pending);
    assert!(instruction.estimate.as_ref().unwrap().reported.is_none());
    assert_eq!(runner.count(), 0, "a one-call confirm asks no quote");

    // An answer is written pending.
    let (workspace, commit) = prepared(client, &repo, "asker", HARNESS).await;
    let asked = client
        .create_comment(CreateCommentRequest {
            repo: repo.id.clone(),
            workspace: workspace.id.clone(),
            revision: commit.clone(),
            kind: CommentKind::HelpRequest.into(),
            text: "Which?".into(),
            help: Some(HelpInput {
                reason: HelpReason::Decision.into(),
                tried: "read docs".into(),
                question: "TOML or YAML?".into(),
                conflict: String::new(),
                while_blocked: false,
            }),
            client_session: "asker-session".into(),
            ..CreateCommentRequest::default()
        })
        .await
        .unwrap()
        .comment
        .unwrap();
    let answer = client
        .create_comment(CreateCommentRequest {
            repo: repo.id.clone(),
            revision: commit.clone(),
            reply_to: asked.id.clone(),
            kind: CommentKind::Instruction.into(),
            text: "Use TOML.".into(),
            ..CreateCommentRequest::default()
        })
        .await
        .unwrap()
        .comment
        .unwrap();
    let instruction = answer.instruction.as_ref().unwrap();
    assert_eq!(instruction.state(), InstructionState::Pending);
    assert!(instruction.estimate.as_ref().unwrap().reported.is_none());
    assert_eq!(runner.count(), 0, "an answer asks no quote");

    // An entry with quote = false asks nothing.
    let quiet = plain_runner().await;
    let secrets = secret(&[&OLD_SECRET]);
    let mut entry = entry("runner", &quiet.url(), &secrets.path);
    entry.delay = Duration::from_hours(1);
    let (daemon, repo) = daemon_with(move |config| config.file.webhooks.push(entry)).await;
    let client = &daemon.client;
    let (_, commit) = prepared(client, &repo, SESSION, HARNESS).await;
    let comment = add_instruction(client, &repo.id, &commit, "quiet").await;
    let estimate = comment
        .instruction
        .as_ref()
        .unwrap()
        .estimate
        .as_ref()
        .unwrap();
    assert!(estimate.reported.is_none());
    assert!(
        estimate
            .unknown
            .iter()
            .any(|line| line == reef_daemon::comments::TOKENS_UNKNOWN),
        "{:?}",
        estimate.unknown
    );
    assert_eq!(quiet.count(), 0, "quote = false sends no quote request");
}

// 65.
#[tokio::test(flavor = "multi_thread")]
async fn a_confirm_during_the_quote_keeps_the_estimate_it_saw() {
    let runner = plain_runner().await;
    let secrets = secret(&[&OLD_SECRET]);
    let (daemon, repo) = one_quote_entry(&runner.url(), &secrets.path).await;
    let client = &daemon.client;
    let (_, commit) = prepared(client, &repo, SESSION, HARNESS).await;
    runner.set_delay(2_000);
    runner.set_body(QUOTE_BODY);
    let creating = {
        let client = client.clone();
        let repo_id = repo.id.clone();
        let commit = commit.clone();
        tokio::spawn(async move {
            client
                .create_comment(CreateCommentRequest {
                    repo: repo_id,
                    revision: commit,
                    kind: CommentKind::Instruction.into(),
                    text: "confirm meanwhile".into(),
                    ..CreateCommentRequest::default()
                })
                .await
                .unwrap()
        })
    };
    until("the quote request", || runner.count() == 1).await;
    let listed = client
        .list_comments(
            ListCommentsRequest {
                repo: repo.id.clone(),
                ..ListCommentsRequest::default()
            },
            0,
        )
        .await
        .unwrap();
    let pending = listed
        .items
        .iter()
        .find(|item| item.text == "confirm meanwhile")
        .expect("the instruction is written");
    let original = pending
        .instruction
        .as_ref()
        .unwrap()
        .estimate
        .as_ref()
        .unwrap()
        .clone();
    let id = pending.id.clone();
    let confirmed = confirm(client, &repo.id, &id).await;
    assert_eq!(
        confirmed.instruction.as_ref().unwrap().state(),
        InstructionState::Pending
    );
    let response = creating.await.unwrap();
    let returned = response.comment.unwrap();
    let returned_estimate = returned
        .instruction
        .as_ref()
        .unwrap()
        .estimate
        .as_ref()
        .unwrap();
    assert!(returned_estimate.reported.is_none(), "the quote is dropped");
    assert_eq!(returned_estimate.digest, original.digest);
    let stored = client
        .get_comment(GetCommentRequest {
            repo: repo.id.clone(),
            id,
        })
        .await
        .unwrap()
        .comment
        .unwrap();
    assert_eq!(
        stored.instruction.as_ref().unwrap().state(),
        InstructionState::Pending
    );
    let stored_estimate = stored
        .instruction
        .as_ref()
        .unwrap()
        .estimate
        .as_ref()
        .unwrap();
    assert!(stored_estimate.reported.is_none());
    assert_eq!(stored_estimate.digest, original.digest);
    assert_eq!(stored_estimate.unknown, original.unknown);
    runner.set_delay(0);
}
