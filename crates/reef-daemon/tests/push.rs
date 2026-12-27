//! Web Push through the daemon (R3.40, ADR 0119, tests 40 to 49): a TLS
//! push service in the process with a test CA, the outbound guard's
//! resolver and roots replaced, and a scratch daemon. The server counts
//! connections and records each request, so a test can say nothing was sent.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair, PKCS_ECDSA_P256_SHA256};
use reef_api::v1::{CommentKind, CreateCommentRequest, HelpInput, HelpReason};
use reef_daemon::config::Config;
use reef_daemon::db::{Cursor, Digest, RemoteTokenRow, TokenScope};
use reef_daemon::testing::push::{self, TestTransport};
use reef_daemon::testing::{TestDaemon, no_automatic_snapshots};
use reef_testing::synth::Preset;
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

const ORIGIN: &str = "https://phone.test:7470";

/// One request the push service saw.
#[derive(Clone, Debug)]
struct Seen {
    host: String,
    path: String,
    topic: String,
    body: Vec<u8>,
}

/// An in-process push service over TLS, with a CA of its own.
struct Server {
    addr: std::net::SocketAddr,
    roots: Arc<rustls::ClientConfig>,
    status: AtomicU16,
    retry_after: AtomicU16,
    connections: AtomicUsize,
    seen: Mutex<Vec<Seen>>,
    refuse: Arc<AtomicBool>,
    /// How long a complete answer's connection stays open before the close.
    hold: AtomicU16,
}

impl Server {
    async fn start() -> Arc<Server> {
        let ca_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let mut ca_params = CertificateParams::new(Vec::new()).unwrap();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca = ca_params.self_signed(&ca_key).unwrap();
        let issuer = rcgen::Issuer::from_params(&ca_params, &ca_key);
        let leaf_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let leaf = CertificateParams::new(vec!["fcm.googleapis.com".to_owned()])
            .unwrap()
            .signed_by(&leaf_key, &issuer)
            .unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(ca.der().clone()).unwrap();
        let roots = reef_client::http::config(roots).unwrap();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(leaf.der().to_vec())],
                PrivatePkcs8KeyDer::from(leaf_key.serialize_der()).into(),
            )
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = Arc::new(Server {
            addr,
            roots,
            status: AtomicU16::new(201),
            retry_after: AtomicU16::new(0),
            connections: AtomicUsize::new(0),
            seen: Mutex::new(Vec::new()),
            refuse: Arc::new(AtomicBool::new(false)),
            hold: AtomicU16::new(0),
        });
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
        let mine = Arc::clone(&server);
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
                    mine.seen.lock().unwrap().push(request);
                    let status = mine.status.load(Ordering::Relaxed);
                    let retry = mine.retry_after.load(Ordering::Relaxed);
                    let extra = if retry > 0 {
                        format!("Retry-After: {retry}\r\n")
                    } else {
                        String::new()
                    };
                    let answer = format!("HTTP/1.1 {status} X\r\n{extra}Content-Length: 0\r\n\r\n");
                    let _ = stream.write_all(answer.as_bytes()).await;
                    // A push service may answer and keep the connection open.
                    let hold = mine.hold.load(Ordering::Relaxed);
                    if hold > 0 {
                        tokio::time::sleep(Duration::from_millis(u64::from(hold))).await;
                    }
                    let _ = stream.shutdown().await;
                });
            }
        });
        server
    }

    fn transport(&self) -> TestTransport {
        let refuse = Arc::clone(&self.refuse);
        let answers = vec!["127.0.0.1".parse().unwrap()];
        TestTransport {
            resolver: Arc::new(move |_| {
                if refuse.load(Ordering::Relaxed) {
                    Vec::new()
                } else {
                    answers.clone()
                }
            }),
            roots: Arc::clone(&self.roots),
            allow_private: true,
            port: self.addr.port(),
        }
    }

    /// A transport whose name answers `answers` in that order, all at this
    /// server's port: the guard tries them until one connects.
    fn transport_via(&self, answers: &[&str]) -> TestTransport {
        let answers: Vec<std::net::IpAddr> =
            answers.iter().map(|addr| addr.parse().unwrap()).collect();
        TestTransport {
            resolver: Arc::new(move |_| answers.clone()),
            roots: Arc::clone(&self.roots),
            allow_private: true,
            port: self.addr.port(),
        }
    }

    fn requests(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    fn topics(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|seen| seen.topic.clone())
            .collect()
    }

    fn set_status(&self, status: u16) {
        self.status.store(status, Ordering::Relaxed);
    }
}

async fn read_request(
    stream: &mut tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
) -> Option<Seen> {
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
    let path = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or_default()
        .to_owned();
    let mut host = String::new();
    let mut topic = String::new();
    let mut length = 0;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let value = value.trim();
            match name.trim().to_ascii_lowercase().as_str() {
                "host" => host = value.to_owned(),
                "topic" => topic = value.to_owned(),
                "content-length" => length = value.parse().unwrap_or(0),
                _ => {}
            }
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
        host,
        path,
        topic,
        body,
    })
}

fn push_on(config: &mut Config) {
    no_automatic_snapshots(config);
    config.file.history.enabled = false;
    config.file.remote.names = vec!["phone.test".to_owned()];
    ORIGIN.clone_into(&mut config.file.remote.origin);
    config.file.remote.push = true;
}

async fn daemon() -> (TestDaemon, String) {
    let (daemon, repo) = TestDaemon::with_synthetic_repo_and(Preset::Small, push_on).await;
    daemon.handle.state().manager.scheduler().pause_watcher();
    let id = repo.id;
    (daemon, id)
}

/// A device token row and a subscription for it, at the one endpoint every
/// test but a pair of rows shares.
fn subscribe(daemon: &TestDaemon, token: &str) {
    subscribe_at(daemon, token, "https://fcm.googleapis.com/wp/one");
}

/// The same, at an endpoint of its own: a subscription is keyed by endpoint,
/// so two live rows need two.
fn subscribe_at(daemon: &TestDaemon, token: &str, endpoint: &str) {
    let state = daemon.handle.state();
    state
        .db
        .insert_remote_token(
            &RemoteTokenRow {
                id: token.to_owned(),
                name: token.to_owned(),
                scope: TokenScope::Device,
                digest: Digest::default(),
                previous_digest: None,
                previous_until: None,
                created_at: reef_daemon::model::Timestamp(1),
                expires_at: None,
                rotated_at: None,
                revoked_at: None,
                last_used_at: None,
                last_used_from: None,
                identity_id: None,
                device_origin: Some(ORIGIN.to_owned()),
            },
            None,
        )
        .unwrap();
    let random = ring::rand::SystemRandom::new();
    let private =
        ring::agreement::EphemeralPrivateKey::generate(&ring::agreement::ECDH_P256, &random)
            .unwrap();
    let p256dh = private.compute_public_key().unwrap().as_ref().to_vec();
    push::subscribe(state, token, endpoint, p256dh, vec![7; 16]).unwrap();
    push::start(state);
}

/// Asks for help once, which raises one needs-you-now item; its id.
async fn ask(daemon: &TestDaemon, repo: &str) -> String {
    let workspace = daemon
        .client
        .create_workspace(reef_api::v1::CreateWorkspaceRequest {
            repo: repo.to_owned(),
            owner: "push-test@example".to_owned(),
            ..reef_api::v1::CreateWorkspaceRequest::default()
        })
        .await
        .unwrap()
        .workspace
        .unwrap();
    let request = CreateCommentRequest {
        repo: repo.to_owned(),
        workspace: workspace.id,
        revision: "@".to_owned(),
        kind: CommentKind::HelpRequest.into(),
        text: "Which config format does this repository use?".to_owned(),
        help: Some(HelpInput {
            reason: HelpReason::Decision.into(),
            tried: "read docs/config.md".to_owned(),
            question: "TOML or YAML?".to_owned(),
            conflict: String::new(),
            while_blocked: false,
        }),
        ..CreateCommentRequest::default()
    };
    daemon
        .client
        .create_comment(request)
        .await
        .unwrap()
        .comment
        .unwrap()
        .id
}

async fn until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while !ready() {
        assert!(tokio::time::Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn set_cursor(daemon: &TestDaemon, token: &str, through: u64) {
    let state = daemon.handle.state();
    let row = state.db.push_subscription(token).unwrap().unwrap();
    state
        .db
        .set_push_cursor(
            &row.id,
            &Cursor {
                epoch: row.cursor.map(|cursor| cursor.epoch).unwrap_or_default(),
                through,
            },
        )
        .unwrap();
}

fn row(daemon: &TestDaemon, token: &str) -> Option<reef_daemon::db::PushRow> {
    daemon.handle.state().db.push_subscription(token).unwrap()
}

/// Waits for the first board's quiet pass to write this row's cursor.
async fn settled(daemon: &TestDaemon, token: &str) {
    until("the first board", || cursor(daemon, token).is_some()).await;
}

fn cursor(daemon: &TestDaemon, token: &str) -> Option<Cursor> {
    daemon
        .handle
        .state()
        .db
        .push_subscription(token)
        .unwrap()
        .and_then(|row| row.cursor)
}

// R3.40 43: every status means one thing, and a redirect is not followed.
#[tokio::test(flavor = "multi_thread")]
async fn statuses_mean_one_thing() {
    let server = Server::start().await;
    let (daemon, repo) = daemon().await;
    let state = daemon.handle.state();
    push::set_transport(state, server.transport());
    let comment = ask(&daemon, &repo).await;
    let _ = comment;

    // A 201 moves the cursor, and nothing is failing.
    subscribe(&daemon, "psh_ok");
    push::start(state);
    settled(&daemon, "psh_ok").await;
    set_cursor(&daemon, "psh_ok", 0);
    push::wake(state);
    until("a first push", || server.requests() == 1).await;
    until("its cursor", || {
        cursor(&daemon, "psh_ok").is_some_and(|c| c.through > 0)
    })
    .await;
    let seen = server.seen.lock().unwrap()[0].clone();
    assert_eq!(seen.host, "fcm.googleapis.com");
    assert_eq!(seen.path, "/wp/one");
    assert_eq!(seen.body.len(), 16 + 4 + 1 + 65 + 1024 + 16);
    assert!(
        !seen.body.windows(8).any(|window| window == b"web_push"),
        "the body is encrypted"
    );
    let accepted = row(&daemon, "psh_ok").unwrap();
    assert_eq!(accepted.last_status, Some(201));
    assert_eq!(accepted.last_error, None);
    assert_eq!(accepted.failing_since, None);

    // 404 and 410 delete the row.
    for (token, status) in [("psh_404", 404), ("psh_410", 410)] {
        subscribe(&daemon, token);
        settled(&daemon, token).await;
        set_cursor(&daemon, token, 0);
        server.set_status(status);
        let before = server.requests();
        push::wake(state);
        until("a gone answer", || server.requests() > before).await;
        until("the row to go", || row(&daemon, token).is_none()).await;
    }

    // 429 keeps the row and waits, 500 and 403 keep it and fail, and a 301
    // is not followed.
    for (token, status) in [
        ("psh_429", 429),
        ("psh_500", 500),
        ("psh_403", 403),
        ("psh_301", 301),
    ] {
        subscribe(&daemon, token);
        settled(&daemon, token).await;
        set_cursor(&daemon, token, 0);
        server.set_status(status);
        server
            .retry_after
            .store(u16::from(status == 429), Ordering::Relaxed);
        let before = server.requests();
        push::wake(state);
        until("an answer", || server.requests() > before).await;
        until("its row", || {
            row(&daemon, token).is_some_and(|row| row.last_status == Some(status))
        })
        .await;
        assert!(row(&daemon, token).is_some(), "{status} keeps the row");
    }

    // No route: no connection and no answer, and the row says so.
    server.refuse.store(true, Ordering::Relaxed);
    subscribe(&daemon, "psh_route");
    settled(&daemon, "psh_route").await;
    set_cursor(&daemon, "psh_route", 0);
    push::wake(state);
    until("an unanswered push", || {
        row(&daemon, "psh_route").is_some_and(|row| row.last_status == Some(0))
    })
    .await;
    assert!(row(&daemon, "psh_route").unwrap().last_error.is_some());
}

// Review: an unreachable first answer is no failure. The name answers with an
// IPv6 loopback address nothing listens on and then the server's IPv4 one,
// and the delivery is accepted at the second.
#[tokio::test(flavor = "multi_thread")]
async fn an_unreachable_first_answer_falls_through() {
    let server = Server::start().await;
    let (daemon, repo) = daemon().await;
    let state = daemon.handle.state();
    push::set_transport(state, server.transport_via(&["::1", "127.0.0.1"]));
    ask(&daemon, &repo).await;
    subscribe(&daemon, "psh_fall");
    settled(&daemon, "psh_fall").await;
    set_cursor(&daemon, "psh_fall", 0);
    push::wake(state);
    until("the second address's answer", || server.requests() == 1).await;
    until("the accepted row", || {
        row(&daemon, "psh_fall").is_some_and(|row| row.last_status == Some(201))
    })
    .await;
    assert_eq!(
        server.requests(),
        1,
        "one message, at the address that answers"
    );
}

// R3.40 42: the cursor moves only after an accepted message; a failed send
// then an answered item sends nothing; a restart sends nothing again; a
// crash between send and cursor sends once more with the same topic.
#[tokio::test(flavor = "multi_thread")]
async fn the_cursor_follows_an_accepted_message() {
    let server = Server::start().await;
    let (daemon, repo) = daemon().await;
    let state = daemon.handle.state();
    push::set_transport(state, server.transport());
    subscribe(&daemon, "psh_one");
    push::start(state);
    settled(&daemon, "psh_one").await;
    let comment = ask(&daemon, &repo).await;
    until("a push", || {
        cursor(&daemon, "psh_one").is_some_and(|c| c.through > 0)
    })
    .await;
    assert_eq!(server.requests(), 1);
    let topic = server.topics()[0].clone();

    // A crash between the send and its cursor write: the same raise sends
    // again with the same topic.
    set_cursor(&daemon, "psh_one", 0);
    push::wake(state);
    until("the second send", || server.requests() == 2).await;
    assert_eq!(
        server.topics()[1],
        topic,
        "a repeated raise keeps its Topic"
    );

    // A failed send leaves the number.
    subscribe(&daemon, "psh_fail");
    settled(&daemon, "psh_fail").await;
    set_cursor(&daemon, "psh_fail", 0);
    server.set_status(500);
    let before = server.requests();
    push::wake(state);
    until("a failed send", || server.requests() > before).await;
    assert_eq!(cursor(&daemon, "psh_fail").unwrap().through, 0);

    // The item is answered, so the next pass has nothing to send.
    daemon
        .client
        .withdraw_help_request(reef_api::v1::WithdrawHelpRequestRequest {
            repo: repo.clone(),
            id: comment,
            ..reef_api::v1::WithdrawHelpRequestRequest::default()
        })
        .await
        .unwrap();
    server.set_status(201);
    let before = server.requests();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    push::wake(state);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(server.requests(), before, "an answered item sends nothing");

    // A restart keeps the cursor, so nothing is sent again.
    let daemon = daemon.restart().await;
    push::set_transport(daemon.handle.state(), server.transport());
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(server.requests(), before, "a restart sends nothing again");
}

// R3.40 46: `[remote] push = false` deletes the rows and never connects.
#[tokio::test(flavor = "multi_thread")]
async fn push_off_deletes_and_stops() {
    let server = Server::start().await;
    let daemon = TestDaemon::start_with(|config| {
        push_on(config);
        config.file.remote.push = false;
    })
    .await;
    subscribe(&daemon, "psh_off");
    assert!(row(&daemon, "psh_off").is_some());
    let daemon = daemon.restart().await;
    assert!(
        row(&daemon, "psh_off").is_none(),
        "push off deletes the row"
    );
    push::set_transport(daemon.handle.state(), server.transport());
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert_eq!(server.connections.load(Ordering::Relaxed), 0);
}

// R3.40 49: with one subscription and no change, no board read and no
// database write in 10 minutes.
#[tokio::test(flavor = "multi_thread")]
async fn an_idle_subscription_costs_nothing() {
    let server = Server::start().await;
    let (daemon, _) = daemon().await;
    let state = daemon.handle.state();
    push::set_transport(state, server.transport());
    subscribe(&daemon, "psh_idle");
    push::start(state);
    settled(&daemon, "psh_idle").await;
    // Let the board settle, then watch a real interval: nothing polls, so
    // the counts cannot move without a trigger.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let reads = state.inbox.read_count();
    let writes = state.db.total_changes();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(state.inbox.read_count(), reads, "no board read while idle");
    assert_eq!(state.db.total_changes(), writes, "no write while idle");
    assert_eq!(server.requests(), 0);
}

// Review: a row deleted while its retry waits leaves no deadline behind. The
// other row's first board is quiet, so past the deleted row's wait the task
// has nothing to do: it makes no pass, reads no board and writes nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_rows_wait_does_not_keep_the_task_busy() {
    let server = Server::start().await;
    let (daemon, repo) = daemon().await;
    let state = daemon.handle.state();
    push::set_transport(state, server.transport());
    ask(&daemon, &repo).await;
    subscribe_at(&daemon, "psh_gone", "https://fcm.googleapis.com/wp/gone");
    settled(&daemon, "psh_gone").await;
    subscribe_at(&daemon, "psh_kept", "https://fcm.googleapis.com/wp/kept");
    settled(&daemon, "psh_kept").await;
    // The item is news to the row that is about to go, and to no other.
    set_cursor(&daemon, "psh_gone", 0);
    // A 429 asking for a second schedules a wait the test can outlive.
    server.set_status(429);
    server.retry_after.store(1, Ordering::Relaxed);
    let before = server.requests();
    push::wake(state);
    until("the slow answer", || server.requests() > before).await;
    until("its wait", || {
        row(&daemon, "psh_gone").is_some_and(|row| row.last_status == Some(429))
    })
    .await;
    // Unpaired, revoked or gone: the row is deleted while its wait stands.
    state.db.delete_push_subscription("psh_gone").unwrap();
    push::wake(state);
    // Five seconds past the old deadline, five times the wait: a pass for the
    // wake and any board change, and no timer the deleted row left behind.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let passes = push::passes(state);
    let reads = state.inbox.read_count();
    let writes = state.db.total_changes();
    tokio::time::sleep(Duration::from_secs(5)).await;
    let spun = push::passes(state) - passes;
    assert!(
        spun <= 2,
        "a deleted row's wait spun the task: {spun} passes in five seconds"
    );
    assert_eq!(
        state.inbox.read_count(),
        reads,
        "no board read while it waits"
    );
    assert_eq!(state.db.total_changes(), writes, "no write while it waits");
}

// R3.40 45: another VAPID key skips the row, and the status says to
// subscribe again.
#[tokio::test(flavor = "multi_thread")]
async fn another_key_skips_the_row() {
    let server = Server::start().await;
    let (daemon, repo) = daemon().await;
    let state = daemon.handle.state();
    push::set_transport(state, server.transport());
    ask(&daemon, &repo).await;
    subscribe(&daemon, "psh_key");
    settled(&daemon, "psh_key").await;
    set_cursor(&daemon, "psh_key", 0);
    push::wake(state);
    until("the first send", || server.requests() == 1).await;
    // Another key, as a restore makes: the row is still there, under the
    // old fingerprint.
    std::fs::remove_file(state.config.paths.remote.join("push.pem")).unwrap();
    let daemon = daemon.restart().await;
    let state = daemon.handle.state();
    push::set_transport(state, server.transport());
    set_cursor(&daemon, "psh_key", 0);
    let before = server.requests();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    push::wake(state);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(server.requests(), before, "another key's row is skipped");
    let status = push::status(state, "psh_key").unwrap();
    assert!(status.available);
    assert!(!status.subscribed);
    assert!(
        status.message.contains("Turn them on again"),
        "{}",
        status.message
    );
    assert!(
        row(&daemon, "psh_key").is_some(),
        "the row waits for a re-subscribe"
    );
}

// ---- a device's own subscription, through the listener (R3.40 8) ----

const SUBSCRIBE: &str = "/reef.api.v1.PushService/SubscribePush";
const PUSH_STATUS: &str = "/reef.api.v1.PushService/GetPushStatus";
const REDEEM: &str = "/reef.api.v1.RemoteService/RedeemPairing";
const AT_ORIGIN: &str = "phone.test:7470";

/// Push on, and the listener on loopback at the origin the tests pair at.
fn listener_on(config: &mut Config) {
    push_on(config);
    config.file.remote.enabled = true;
    "127.0.0.1:0".clone_into(&mut config.file.remote.listen);
}

/// The listener's address, once it has bound.
async fn listening(daemon: &TestDaemon) -> std::net::SocketAddr {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(addr) = daemon.handle.state().remote.bound_addr() {
            return addr;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the listener never bound"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A client that trusts the listener's generated certificate, as the phone
/// did when it was paired.
fn roots(daemon: &TestDaemon) -> Arc<rustls::ClientConfig> {
    let text = std::fs::read_to_string(daemon.state_dir().join("remote/cert.pem")).unwrap();
    let der = reef_evidence::keys::pem_decode(&text, "CERTIFICATE").unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(CertificateDer::from(der.to_vec())).unwrap();
    reef_client::http::config(roots).unwrap()
}

/// One unary gRPC-web call at the listener: the answer's HTTP status, and
/// its message when it carries one. A refusal is trailers only.
async fn call(
    addr: std::net::SocketAddr,
    client: &Arc<rustls::ClientConfig>,
    path: &str,
    bearer: &str,
    message: &impl prost::Message,
) -> (u16, Vec<u8>) {
    let encoded = message.encode_to_vec();
    let mut framed = vec![0];
    framed.extend_from_slice(&u32::try_from(encoded.len()).unwrap().to_be_bytes());
    framed.extend(encoded);
    let headers = [
        (
            "content-type".to_owned(),
            "application/grpc-web+proto".to_owned(),
        ),
        ("origin".to_owned(), ORIGIN.to_owned()),
        ("authorization".to_owned(), format!("Bearer {bearer}")),
    ];
    let answer = reef_client::http::send(
        &[addr],
        Some("phone.test"),
        Some(Arc::clone(client)),
        &reef_client::http::Request {
            method: "POST",
            host_header: AT_ORIGIN,
            path,
            headers: &headers,
            body: Some(&framed),
            max_response: 64 << 10,
        },
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    // `0x00` opens a gRPC-web message; a trailer frame opens `0x80`.
    let body = if answer.body.first() == Some(&0) && answer.body.len() >= 5 {
        let length = u32::from_be_bytes(answer.body[1..5].try_into().unwrap()) as usize;
        answer.body[5..5 + length].to_vec()
    } else {
        Vec::new()
    };
    (answer.status, body)
}

/// Pairs a device through the listener: its token row and its bearer.
async fn pair(
    daemon: &TestDaemon,
    addr: std::net::SocketAddr,
    client: &Arc<rustls::ClientConfig>,
) -> (reef_api::v1::RemoteToken, String) {
    let code = daemon
        .client
        .start_pairing("iphone", "", None)
        .await
        .unwrap()
        .code;
    let (status, body) = call(
        addr,
        client,
        REDEEM,
        &format!("reef_pair_{code}"),
        &reef_api::v1::RedeemPairingRequest {},
    )
    .await;
    assert_eq!(status, 200, "the pairing was redeemed");
    let answer: reef_api::v1::RedeemPairingResponse =
        prost::Message::decode(body.as_slice()).unwrap();
    (answer.token.unwrap(), answer.secret)
}

// R3.40 8 and 44: a paired device subscribes through the listener. A blob
// shaped like a point that is no P-256 point is refused and stored nowhere;
// a real one is stored, its welcome reaches the push service once, and
// GetPushStatus at the origin names the key, the row and the delivery.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_subscribes_through_the_listener() {
    let server = Server::start().await;
    let (daemon, _repo) = TestDaemon::with_synthetic_repo_and(Preset::Small, listener_on).await;
    daemon.handle.state().manager.scheduler().pause_watcher();
    let addr = listening(&daemon).await;
    let client = roots(&daemon);
    let state = daemon.handle.state();
    push::set_transport(state, server.transport());
    let (token, secret) = pair(&daemon, addr, &client).await;

    // 65 bytes starting `0x04` are the shape of a point, not a point.
    let mut not_a_point = vec![0x04_u8];
    not_a_point.extend([0_u8; 64]);
    let random = ring::rand::SystemRandom::new();
    let private =
        ring::agreement::EphemeralPrivateKey::generate(&ring::agreement::ECDH_P256, &random)
            .unwrap();
    let p256dh = private.compute_public_key().unwrap().as_ref().to_vec();
    let subscribe = |p256dh: Vec<u8>| reef_api::v1::SubscribePushRequest {
        endpoint: "https://fcm.googleapis.com/wp/one".to_owned(),
        p256dh,
        auth: vec![7; 16],
    };
    let (status, body) = call(addr, &client, SUBSCRIBE, &secret, &subscribe(not_a_point)).await;
    assert_eq!(status, 200, "a refusal is still a gRPC-web answer");
    assert!(body.is_empty(), "a refused subscription answers none");
    assert!(
        row(&daemon, &token.id).is_none(),
        "an invalid point is stored nowhere"
    );

    let (status, body) = call(addr, &client, SUBSCRIBE, &secret, &subscribe(p256dh)).await;
    assert_eq!(status, 200);
    let answer: reef_api::v1::SubscribePushResponse =
        prost::Message::decode(body.as_slice()).unwrap();
    until("the welcome", || server.requests() == 1).await;
    let stored = row(&daemon, &token.id).expect("the row was stored");
    assert_eq!(stored.last_status, Some(201), "the welcome was accepted");
    let welcome = answer.welcome.expect("the answer names the welcome");
    assert_eq!(welcome.status, 201);
    assert_eq!(
        welcome.status,
        i32::from(stored.last_status.unwrap_or_default()),
        "the answer's welcome is the delivery the row kept"
    );
    assert_eq!(
        answer
            .subscription
            .and_then(|subscription| subscription.last)
            .map(|last| last.status),
        Some(201)
    );

    // GetPushStatus over the listener: the same answer the socket-side
    // helper gives, with the key the row was made for.
    let (status, body) = call(
        addr,
        &client,
        PUSH_STATUS,
        &secret,
        &reef_api::v1::GetPushStatusRequest {},
    )
    .await;
    assert_eq!(status, 200);
    let reported: reef_api::v1::GetPushStatusResponse =
        prost::Message::decode(body.as_slice()).unwrap();
    let socket = push::status(state, &token.id).unwrap();
    assert!(reported.available, "{reported:?}");
    assert!(reported.subscribed, "{reported:?}");
    assert_ne!(reported.application_server_key, "");
    assert_eq!(
        reported.application_server_key,
        socket.application_server_key
    );
}

// A push service may answer a welcome and keep the connection open. The
// answer ends at its `Content-Length`, so the subscription records 201 and
// returns the stored row well before the close.
#[tokio::test(flavor = "multi_thread")]
async fn a_welcome_ends_at_its_length_not_the_close() {
    let server = Server::start().await;
    server.hold.store(2000, Ordering::Relaxed);
    let (daemon, _repo) = TestDaemon::with_synthetic_repo_and(Preset::Small, listener_on).await;
    daemon.handle.state().manager.scheduler().pause_watcher();
    let addr = listening(&daemon).await;
    let client = roots(&daemon);
    let state = daemon.handle.state();
    push::set_transport(state, server.transport());
    let (token, secret) = pair(&daemon, addr, &client).await;

    let random = ring::rand::SystemRandom::new();
    let private =
        ring::agreement::EphemeralPrivateKey::generate(&ring::agreement::ECDH_P256, &random)
            .unwrap();
    let p256dh = private.compute_public_key().unwrap().as_ref().to_vec();
    let request = reef_api::v1::SubscribePushRequest {
        endpoint: "https://fcm.googleapis.com/wp/one".to_owned(),
        p256dh,
        auth: vec![7; 16],
    };
    let started = tokio::time::Instant::now();
    let (status, body) = call(addr, &client, SUBSCRIBE, &secret, &request).await;
    let elapsed = started.elapsed();
    assert_eq!(status, 200);
    let answer: reef_api::v1::SubscribePushResponse =
        prost::Message::decode(body.as_slice()).unwrap();
    assert!(
        elapsed < Duration::from_millis(1500),
        "the welcome waited for the close: {elapsed:?}"
    );
    let welcome = answer.welcome.expect("the answer names the welcome");
    assert_eq!(welcome.status, 201);
    let stored = row(&daemon, &token.id).expect("the row was stored");
    assert_eq!(stored.last_status, Some(201), "the welcome was accepted");
    assert_eq!(
        answer
            .subscription
            .and_then(|subscription| subscription.last)
            .map(|last| last.status),
        Some(201)
    );
}

/// R4.03 PR 7 test 4 (ADR 0128 decision 17): on a Reef-backend repository
/// the git RPCs answer `NO_GIT_BACKEND`. Kept in this test binary so its
/// nextest name is `push::git_rpcs_answer_no_git_backend` as the ticket
/// names it.
#[tokio::test(flavor = "multi_thread")]
async fn git_rpcs_answer_no_git_backend() {
    use reef_daemon::client::ClientError;
    use reef_daemon::testing::{TestBackend, TestDaemon};
    let (daemon, repo) = TestDaemon::with_synthetic_repo_on(TestBackend::Reef, Preset::Small).await;
    let check = |error: ClientError| {
        let ClientError::Rpc { status, reason, .. } = &error else {
            panic!("not an RPC error: {error:?}");
        };
        assert_eq!(status.code(), tonic::Code::FailedPrecondition, "{error:?}");
        assert_eq!(reason, reef_api::error::NO_GIT_BACKEND, "{error:?}");
    };
    check(
        daemon
            .client
            .publish_change(reef_api::v1::PublishChangeRequest {
                repo: repo.id.clone(),
                revision: "@".to_owned(),
                ..Default::default()
            })
            .await
            .unwrap_err(),
    );
    check(
        daemon
            .client
            .fetch_git_remote(reef_api::v1::FetchGitRemoteRequest {
                repo: repo.id.clone(),
                ..Default::default()
            })
            .await
            .unwrap_err(),
    );
    check(
        daemon
            .client
            .push_landed(reef_api::v1::PushLandedRequest {
                repo: repo.id.clone(),
                ..Default::default()
            })
            .await
            .unwrap_err(),
    );
}
