//! The remote listener (R2.08, tests 1 to 23): TLS and certificates,
//! tokens and scopes, the WRITE rules, identity on operations, limits,
//! the web UI over TLS, and the socket left as it was. Native gRPC goes
//! through `reef_client::Client::connect_remote`; HTTP/1.1, gRPC-web and
//! the assets through raw TLS and hyper.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

mod common;

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use http_body_util::{BodyExt as _, Full};
use hyper_util::rt::{TokioExecutor, TokioIo};
use reef_api::v1::{
    self, CreateCommentRequest, CreateWorkspaceRequest, DescribeChangeRequest,
    GetDaemonStatusRequest, MoveWorkspaceRequest, PresenceKind, RemoteListenerState, RemoteScope,
    ReportPresenceRequest, SubscribeOperationsRequest, SubscribePresenceRequest,
    TransitionChangeRequest, UploadArtifactRequest,
};
use reef_daemon::artifacts::ArtifactLock;
use reef_daemon::client::remote::{RemoteTarget, RemoteUrl, TlsFailure, Token};
use reef_daemon::client::{Client, ClientError};
use reef_daemon::config::Config;
use reef_daemon::testing::{
    CreateHold, SyntheticRepo, TestDaemon, base_caller_gone, hold_creates, hold_rewrites,
    hold_transitions, no_automatic_snapshots, rewrite_caller_gone, rewrite_reached,
    snapshot_caller_gone, transition_caller_gone, transition_reached, web_connector,
};
use reef_lib::error::Classify as _;
use reef_testing::synth::Preset;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tonic::codegen::Bytes;
use tonic::codegen::http::{self, Method, StatusCode};

const SECOND: Duration = Duration::from_secs(1);

/// Turns the remote listener on, on a kernel-chosen loopback port, with
/// `localhost` as its name.
fn remote_on(config: &mut Config) {
    config.file.remote.enabled = true;
    "127.0.0.1:0".clone_into(&mut config.file.remote.listen);
    config.file.remote.names = vec!["localhost".to_owned()];
}

/// A daemon with the listener on, once it listens: the daemon, its address
/// and its fingerprint.
async fn daemon_with(configure: impl FnOnce(&mut Config)) -> (TestDaemon, SocketAddr, String) {
    let daemon = TestDaemon::start_with(|config| {
        remote_on(config);
        configure(config);
    })
    .await;
    let addr = listening(&daemon).await;
    let fingerprint = fingerprint_of(&daemon).await;
    (daemon, addr, fingerprint)
}

async fn listening(daemon: &TestDaemon) -> SocketAddr {
    let deadline = Instant::now() + 10 * SECOND;
    loop {
        if let Some(addr) = daemon.handle.state().remote.bound_addr() {
            return addr;
        }
        assert!(Instant::now() < deadline, "the remote listener never bound");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn remote_status(daemon: &TestDaemon) -> v1::RemoteListener {
    daemon
        .client
        .daemon_status(true)
        .await
        .unwrap()
        .remote
        .unwrap()
}

async fn fingerprint_of(daemon: &TestDaemon) -> String {
    remote_status(daemon).await.certificate.unwrap().fingerprint
}

/// A new token's bearer string.
async fn token(daemon: &TestDaemon, name: &str, scope: RemoteScope) -> String {
    daemon
        .client
        .create_remote_token(name, scope, Some(Duration::from_hours(1)))
        .await
        .unwrap()
        .secret
}

fn target(addr: SocketAddr, fingerprint: Option<&str>, token: Option<&str>) -> RemoteTarget {
    RemoteTarget {
        name: None,
        url: RemoteUrl {
            host: addr.ip().to_string(),
            port: addr.port(),
        },
        fingerprint: fingerprint.map(str::to_owned),
        token: token.map(Token::new),
    }
}

async fn connect(addr: SocketAddr, fingerprint: &str, token: &str) -> Client {
    Client::connect_remote(&target(addr, Some(fingerprint), Some(token)))
        .await
        .unwrap()
}

fn reason(error: &ClientError) -> &str {
    error.reason()
}

fn meta<'a>(error: &'a ClientError, key: &str) -> &'a str {
    error.metadata().get(key).map_or("", String::as_str)
}

// ---- raw TLS and HTTP ----

/// Accepts any certificate: these tests check the daemon, not the client's
/// trust, which `Client::connect_remote` covers.
#[derive(Debug)]
struct AnyCert(rustls::crypto::WebPkiSupportedAlgorithms);

impl ServerCertVerifier for AnyCert {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_schemes()
    }
}

async fn tls(
    addr: SocketAddr,
    alpn: &[u8],
) -> std::io::Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyCert(
            provider.signature_verification_algorithms,
        )))
        .with_no_client_auth();
    config.alpn_protocols = vec![alpn.to_vec()];
    let tcp = TcpStream::connect(addr).await?;
    tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(ServerName::try_from("localhost").unwrap(), tcp)
        .await
}

/// One request over TLS; HTTP/2 when `h2`, else HTTP/1.1. The whole body.
async fn send(
    addr: SocketAddr,
    h2: bool,
    request: http::Request<Full<Bytes>>,
) -> (http::response::Parts, Bytes, Option<http::HeaderMap>) {
    let response = open(addr, h2, request).await;
    let (parts, body) = response.into_parts();
    let collected = body.collect().await.unwrap();
    let trailers = collected.trailers().cloned();
    (parts, collected.to_bytes(), trailers)
}

/// One request over TLS; the response with its body unread.
async fn open(
    addr: SocketAddr,
    h2: bool,
    request: http::Request<Full<Bytes>>,
) -> http::Response<hyper::body::Incoming> {
    let io = TokioIo::new(
        tls(addr, if h2 { b"h2" } else { b"http/1.1" })
            .await
            .unwrap(),
    );
    if h2 {
        let (mut sender, conn) = hyper::client::conn::http2::handshake(TokioExecutor::new(), io)
            .await
            .unwrap();
        tokio::spawn(conn);
        sender.send_request(request).await.unwrap()
    } else {
        let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await.unwrap();
        tokio::spawn(conn);
        sender.send_request(request).await.unwrap()
    }
}

fn request(
    method: Method,
    host: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Vec<u8>,
) -> http::Request<Full<Bytes>> {
    let mut builder = http::Request::builder()
        .method(method)
        .uri(format!("https://{host}{path}"));
    if !headers.iter().any(|(name, _)| *name == "host") {
        builder = builder.header("host", host);
    }
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    builder.body(Full::new(Bytes::from(body))).unwrap()
}

/// A gRPC message frame around an encoded request.
fn frame(message: &impl prost::Message) -> Vec<u8> {
    let encoded = message.encode_to_vec();
    let mut framed = vec![0];
    framed.extend_from_slice(&u32::try_from(encoded.len()).unwrap().to_be_bytes());
    framed.extend(encoded);
    framed
}

/// The reason in a status's headers or trailers (`grpc-status-details-bin`).
fn reason_in(headers: &http::HeaderMap) -> String {
    tonic::Status::from_header_map(headers)
        .and_then(|status| reef_api::error::detail(&status))
        .map(|detail| detail.reason)
        .unwrap_or_default()
}

/// `path` called over native gRPC with `token` and a default request
/// body: the status's headers (a trailers-only answer, or the trailers).
async fn call_raw(addr: SocketAddr, path: &str, token: &str) -> http::HeaderMap {
    call_at(addr, &format!("localhost:{}", addr.port()), path, token).await
}

/// [`call_raw`], at the authority `host`.
async fn call_at(addr: SocketAddr, host: &str, path: &str, token: &str) -> http::HeaderMap {
    let bearer = format!("Bearer {token}");
    let response = open(
        addr,
        true,
        request(
            Method::POST,
            host,
            path,
            &[
                ("content-type", "application/grpc"),
                ("te", "trailers"),
                ("authorization", &bearer),
            ],
            vec![0, 0, 0, 0, 0],
        ),
    )
    .await;
    let (parts, mut body) = response.into_parts();
    if parts.headers.contains_key("grpc-status") {
        return parts.headers;
    }
    // A stream: its first frame or nothing for a moment means it was let
    // through.
    if reef_daemon::remote::gate_is_streaming(path) {
        return http::HeaderMap::new();
    }
    let mut trailers = http::HeaderMap::new();
    while let Some(frame) = body.frame().await {
        let Ok(frame) = frame else { break };
        if let Ok(found) = frame.into_trailers() {
            trailers = found;
        }
    }
    trailers
}

// ---- 1 to 5: on, off, TLS, certificates ----

// R2.08 1.
#[tokio::test(flavor = "multi_thread")]
async fn off_by_default() {
    let daemon = TestDaemon::start().await;
    assert!(!daemon.handle.state().remote.is_bound());
    let status = remote_status(&daemon).await;
    assert_eq!(status.state, i32::from(RemoteListenerState::Off));
    assert!(status.certificate.is_none());
    // Tokens can be made before the listener is on.
    token(&daemon, "early", RemoteScope::Read).await;
    assert_eq!(remote_status(&daemon).await.live_token_count, 1);
}

// R2.08 2.
#[tokio::test(flavor = "multi_thread")]
async fn generated_certificate() {
    use std::os::unix::fs::PermissionsExt as _;
    let (daemon, addr, fingerprint) = daemon_with(|_| {}).await;
    let dir = daemon.state_dir().join("remote");
    let mode =
        |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&dir), 0o700);
    assert_eq!(mode(&dir.join("key.pem")), 0o600);
    assert_eq!(mode(&dir.join("cert.pem")), 0o600);
    let status = remote_status(&daemon).await;
    assert_eq!(status.state, i32::from(RemoteListenerState::Listening));
    assert_eq!(status.enabled_by, i32::from(v1::RemoteEnabledBy::Config));
    let certificate = status.certificate.unwrap();
    assert_eq!(
        certificate.source,
        i32::from(v1::RemoteCertificateSource::Generated)
    );
    assert!(certificate.subject_names.contains(&"localhost".to_owned()));
    assert!(certificate.subject_names.contains(&"127.0.0.1".to_owned()));
    let presented =
        reef_daemon::client::remote::presented_fingerprint(&target(addr, None, None).url)
            .await
            .unwrap();
    assert_eq!(presented, fingerprint);
    // A restart presents the same key.
    let daemon = daemon.restart().await;
    listening(&daemon).await;
    assert_eq!(fingerprint_of(&daemon).await, fingerprint);
}

/// A self-signed pair for `name` in `dir`: its certificate and key paths.
fn pair(dir: &std::path::Path, name: &str) -> (String, String) {
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let cert = rcgen::CertificateParams::new(vec![name.to_owned()])
        .unwrap()
        .self_signed(&key)
        .unwrap();
    let (cert_path, key_path) = (
        dir.join(format!("{name}.crt")),
        dir.join(format!("{name}.key")),
    );
    std::fs::write(&cert_path, cert.pem()).unwrap();
    std::fs::write(&key_path, key.serialize_pem()).unwrap();
    (
        cert_path.display().to_string(),
        key_path.display().to_string(),
    )
}

// R2.08 3.
#[tokio::test(flavor = "multi_thread")]
async fn supplied_certificate() {
    let files = tempfile::tempdir().unwrap();
    let (cert, key) = pair(files.path(), "localhost");
    let live = (files.path().join("live.crt"), files.path().join("live.key"));
    std::fs::copy(&cert, &live.0).unwrap();
    std::fs::copy(&key, &live.1).unwrap();
    let (live_cert, live_key) = (live.0.display().to_string(), live.1.display().to_string());
    let (daemon, addr, first) = daemon_with(|config| {
        config.file.remote.tls_cert = live_cert;
        config.file.remote.tls_key = live_key;
        config.remote_limits.cert_reload_interval = Duration::from_millis(100);
    })
    .await;
    let status = remote_status(&daemon).await;
    assert_eq!(
        status.certificate.unwrap().source,
        i32::from(v1::RemoteCertificateSource::File)
    );
    // Pinned to the supplied key, a client connects.
    let secret = token(&daemon, "laptop", RemoteScope::Read).await;
    connect(addr, &first, &secret)
        .await
        .daemon_status(true)
        .await
        .unwrap();
    // A new pair is presented without a restart.
    let (cert2, key2) = pair(files.path(), "second");
    std::fs::copy(&cert2, &live.0).unwrap();
    std::fs::copy(&key2, &live.1).unwrap();
    let url = target(addr, None, None).url;
    let deadline = Instant::now() + 5 * SECOND;
    let second = loop {
        tokio::time::sleep(Duration::from_millis(150)).await;
        let presented = reef_daemon::client::remote::presented_fingerprint(&url)
            .await
            .unwrap();
        if presented != first {
            break presented;
        }
        assert!(
            Instant::now() < deadline,
            "the new pair was never presented"
        );
    };
    assert_eq!(fingerprint_of(&daemon).await, second);
    // A broken pair keeps the last one serving and says why.
    std::fs::write(&live.1, "not a key").unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    let presented = reef_daemon::client::remote::presented_fingerprint(&url)
        .await
        .unwrap();
    assert_eq!(presented, second);
    let status = remote_status(&daemon).await;
    assert!(!status.error.is_empty(), "{status:?}");
    // Unreadable files at start: FAILED, and the socket serves.
    drop(daemon);
    let daemon = TestDaemon::start_with(|config| {
        remote_on(config);
        config.file.remote.tls_cert = "/nonexistent/c.pem".to_owned();
        config.file.remote.tls_key = "/nonexistent/k.pem".to_owned();
    })
    .await;
    let deadline = Instant::now() + 5 * SECOND;
    let status = loop {
        let status = remote_status(&daemon).await;
        if status.state == i32::from(RemoteListenerState::Failed) {
            break status;
        }
        assert!(Instant::now() < deadline, "{status:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(status.error.contains("/nonexistent/c.pem"), "{status:?}");
}

// R2.08 4.
#[tokio::test(flavor = "multi_thread")]
async fn no_plaintext() {
    let (daemon, addr, fingerprint) = daemon_with(|_| {}).await;
    for clear in [
        &b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n"[..],
        b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n",
    ] {
        let mut tcp = TcpStream::connect(addr).await.unwrap();
        tcp.write_all(clear).await.unwrap();
        let mut answer = Vec::new();
        let _ = tokio::time::timeout(5 * SECOND, tcp.read_to_end(&mut answer)).await;
        assert!(!answer.starts_with(b"HTTP/"), "{answer:?}");
    }
    // HTTP/1.1 over TLS gets the assets; HTTP/2 native gRPC.
    let host = format!("localhost:{}", addr.port());
    let (parts, _, _) = send(
        addr,
        false,
        request(Method::GET, &host, "/", &[], Vec::new()),
    )
    .await;
    assert_eq!(parts.status, StatusCode::OK);
    let secret = token(&daemon, "laptop", RemoteScope::Read).await;
    connect(addr, &fingerprint, &secret)
        .await
        .daemon_status(true)
        .await
        .unwrap();
}

// R2.08 5.
#[tokio::test(flavor = "multi_thread")]
async fn pin_is_checked_before_the_token() {
    let (daemon, addr, fingerprint) = daemon_with(|_| {}).await;
    let secret = token(&daemon, "laptop", RemoteScope::Read).await;
    let wrong = format!("sha256:{}", "ab".repeat(32));
    let error = Client::connect_remote(&target(addr, Some(&wrong), Some(&secret)))
        .await
        .unwrap_err();
    let ClientError::RemoteTls {
        failure: TlsFailure::PinMismatch { presented, .. },
        ..
    } = &error
    else {
        panic!("{error:?}");
    };
    assert_eq!(*presented, fingerprint);
    assert!(error.advice().unwrap().hint.contains(&fingerprint));
    // No pin, and no root trusts a generated certificate.
    let error = Client::connect_remote(&target(addr, None, Some(&secret)))
        .await
        .unwrap_err();
    assert!(
        matches!(
            &error,
            ClientError::RemoteTls {
                failure: TlsFailure::Untrusted { presented, .. },
                ..
            } if *presented == fingerprint
        ),
        "{error:?}"
    );
    // Nothing reached the gate: the token is still unused.
    let tokens = daemon.client.list_remote_tokens_all(false).await.unwrap();
    assert!(tokens[0].last_used_at.is_none());
}

// ---- 6 to 10: tokens, scopes, rules, identity ----

// R2.08 6.
#[tokio::test(flavor = "multi_thread")]
async fn tokens_are_required() {
    let (daemon, addr, fingerprint) = daemon_with(|_| {}).await;
    let good = token(&daemon, "laptop", RemoteScope::Read).await;
    let (_, rest) = good.split_at(22);
    let unknown_id = format!("reef_0000000000000000_{rest}");
    let wrong_secret = format!("{}{}", &good[..22], "A".repeat(43));
    for bad in ["x", "reef_", unknown_id.as_str(), wrong_secret.as_str()] {
        let error = connect(addr, &fingerprint, bad)
            .await
            .daemon_status(true)
            .await
            .unwrap_err();
        assert_eq!(
            reason(&error),
            reef_api::error::REMOTE_TOKEN_INVALID,
            "{bad}"
        );
        assert_eq!(meta(&error, "state"), "unknown", "{bad}");
        assert_eq!(error.kind(), reef_lib::error::ErrorKind::PermissionDenied);
    }
    // No authorization at all.
    let none = Client::connect_remote(&target(addr, Some(&fingerprint), None))
        .await
        .unwrap();
    let error = none.daemon_status(true).await.unwrap_err();
    assert_eq!(meta(&error, "state"), "unknown");
    // Expired, then revoked: said only to the token's holder.
    let short = daemon
        .client
        .create_remote_token("short", RemoteScope::Read, Some(Duration::from_millis(200)))
        .await
        .unwrap()
        .secret;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let error = connect(addr, &fingerprint, &short)
        .await
        .daemon_status(true)
        .await
        .unwrap_err();
    assert_eq!(meta(&error, "state"), "expired");
    daemon.client.revoke_remote_token("laptop").await.unwrap();
    let error = connect(addr, &fingerprint, &good)
        .await
        .daemon_status(true)
        .await
        .unwrap_err();
    assert_eq!(meta(&error, "state"), "revoked");
    let fresh = token(&daemon, "fresh", RemoteScope::Read).await;
    connect(addr, &fingerprint, &fresh)
        .await
        .daemon_status(true)
        .await
        .unwrap();
}

// R2.08 7.
#[tokio::test(flavor = "multi_thread")]
async fn scopes_cover_every_method() {
    use reef_api::v1::Access;
    let (daemon, addr, _) = daemon_with(|config| {
        config.remote_limits.max_requests_per_token = 1_000;
        config.remote_limits.max_streams_per_token = 1_000;
    })
    .await;
    let read = token(&daemon, "reader", RemoteScope::Read).await;
    let write = token(&daemon, "writer", RemoteScope::Write).await;
    let mut methods: Vec<&str> = reef_api::methods().collect();
    methods.push("/reef.daemon.v0.Daemon/Status");
    for path in methods {
        let access = reef_api::access(path);
        for (scope, token) in [("read", &read), ("write", &write)] {
            let headers = call_raw(addr, path, token).await;
            let denied = reason_in(&headers) == reef_api::error::REMOTE_ACCESS_DENIED;
            let allowed = match access {
                Some(Access::Read) => true,
                Some(Access::Write) => scope == "write" && path != REDEEM,
                _ => false,
            };
            assert_eq!(denied, !allowed, "{path} with a {scope} token: {headers:?}");
            if denied {
                let status = tonic::Status::from_header_map(&headers).unwrap();
                let detail = reef_api::error::detail(&status).unwrap();
                let expected = match access {
                    Some(Access::Write) => "write",
                    Some(Access::Admin) => "admin",
                    _ => "unknown",
                };
                assert_eq!(detail.metadata["access"], expected, "{path}");
                assert_eq!(detail.metadata["scope"], scope, "{path}");
            }
        }
    }
}

/// R4.16: an export writes to a path its caller chooses, so no TCP caller reaches it,
/// whatever its token. `scopes_cover_every_method` follows the schema's level; this holds
/// the level.
#[tokio::test(flavor = "multi_thread")]
async fn export_is_not_served_remotely() {
    let (daemon, addr, _) = daemon_with(|_| {}).await;
    for (name, scope) in [
        ("reader", RemoteScope::Read),
        ("writer", RemoteScope::Write),
    ] {
        let token = token(&daemon, name, scope).await;
        let path = "/reef.api.v1.MaintenanceService/ExportRepository";
        let headers = call_raw(addr, path, &token).await;
        assert_eq!(
            reason_in(&headers),
            reef_api::error::REMOTE_ACCESS_DENIED,
            "{headers:?}"
        );
        let status = tonic::Status::from_header_map(&headers).unwrap();
        let detail = reef_api::error::detail(&status).unwrap();
        assert_eq!(detail.metadata["access"], "admin", "{detail:?}");
    }
}

// R2.08 7, continued: a v1 method this daemon does not know is
// `UNKNOWN_METHOD`, as on the socket, so a newer client names the version
// mismatch; without a token it is still a token refusal.
#[tokio::test(flavor = "multi_thread")]
async fn unknown_methods_are_named() {
    let (daemon, addr, _) = daemon_with(|_| {}).await;
    let read = token(&daemon, "reader", RemoteScope::Read).await;
    let headers = call_raw(addr, "/reef.api.v1.DaemonService/Nope", &read).await;
    assert_eq!(
        reason_in(&headers),
        reef_api::error::UNKNOWN_METHOD,
        "{headers:?}"
    );
    let headers = call_raw(addr, "/reef.api.v1.DaemonService/Nope", "reef_x").await;
    assert_eq!(
        reason_in(&headers),
        reef_api::error::REMOTE_TOKEN_INVALID,
        "{headers:?}"
    );
}

// R2.06: a service's error is a trailers-only answer, its HEADERS frame
// ending the stream, as gRPC requires. A body that hid its end made hyper
// send the headers and then an empty DATA frame with END_STREAM, which
// tonic tolerates and grpcio (the Python SDK) refuses as "Stream removed".
#[tokio::test(flavor = "multi_thread")]
async fn service_errors_are_trailers_only() {
    use http_body::Body as _;
    let (daemon, addr, _) = daemon_with(|_| {}).await;
    let read = token(&daemon, "reader", RemoteScope::Read).await;
    let bearer = format!("Bearer {read}");
    let calls = [
        (
            "/reef.api.v1.WorkspaceService/GetWorkspace",
            frame(&v1::GetWorkspaceRequest {
                workspace: "abcd0123".to_owned(),
                ..v1::GetWorkspaceRequest::default()
            }),
            reef_api::error::WORKSPACE_NOT_FOUND,
        ),
        (
            "/reef.api.v1.OperationService/SubscribeOperations",
            frame(&SubscribeOperationsRequest {
                start: Some(v1::subscribe_operations_request::Start::Cursor(
                    "nope".to_owned(),
                )),
                ..SubscribeOperationsRequest::default()
            }),
            reef_api::error::INVALID_CURSOR,
        ),
    ];
    for (path, body, expected) in calls {
        let response = open(
            addr,
            true,
            request(
                Method::POST,
                &format!("localhost:{}", addr.port()),
                path,
                &[
                    ("content-type", "application/grpc"),
                    ("te", "trailers"),
                    ("authorization", &bearer),
                ],
                body,
            ),
        )
        .await;
        assert_eq!(
            reason_in(response.headers()),
            expected,
            "{path}: {response:?}"
        );
        assert!(
            response.body().is_end_stream(),
            "{path}: the HEADERS frame must end the stream"
        );
    }
}

// Review: an owner cannot carry a remote token's mark into the operations
// that fall back to it.
#[tokio::test(flavor = "multi_thread")]
async fn owners_cannot_forge_a_token() {
    let (daemon, repo, addr, fingerprint) = remote_repo().await;
    let remote = connect(
        addr,
        &fingerprint,
        &token(&daemon, "w", RemoteScope::Write).await,
    )
    .await;
    for client in [&remote, &daemon.client] {
        let error = client
            .create_workspace(CreateWorkspaceRequest {
                repo: repo.id.clone(),
                owner: "x\u{1}0000000000000000\u{1}victim".to_owned(),
                ..CreateWorkspaceRequest::default()
            })
            .await
            .unwrap_err();
        assert_eq!(
            error.kind(),
            reef_lib::error::ErrorKind::InvalidArgument,
            "{error:?}"
        );
    }
}

// Review: a connection that makes no authenticated request within
// `auth_timeout` is closed.
#[tokio::test(flavor = "multi_thread")]
async fn idle_connections_are_closed() {
    let (_daemon, addr, _) = daemon_with(|config| {
        config.remote_limits.auth_timeout = Duration::from_millis(300);
    })
    .await;
    let mut idle = tls(addr, b"http/1.1").await.unwrap();
    let started = Instant::now();
    let mut buffer = [0_u8; 64];
    let read = tokio::time::timeout(5 * SECOND, idle.read(&mut buffer))
        .await
        .expect("the idle connection was never closed");
    assert!(matches!(read, Ok(0) | Err(_)), "{read:?}");
    assert!(started.elapsed() >= Duration::from_millis(250));
}

async fn create(client: &Client, repo: &SyntheticRepo) -> v1::Workspace {
    client
        .create_workspace(CreateWorkspaceRequest {
            repo: repo.id.clone(),
            owner: "remote-test".to_owned(),
            ..CreateWorkspaceRequest::default()
        })
        .await
        .unwrap()
        .workspace
        .unwrap()
}

async fn remote_repo() -> (TestDaemon, SyntheticRepo, SocketAddr, String) {
    remote_repo_with(|_| {}).await
}

async fn remote_repo_with(
    configure: impl FnOnce(&mut Config),
) -> (TestDaemon, SyntheticRepo, SocketAddr, String) {
    let (daemon, repo) = TestDaemon::with_synthetic_repo_and(Preset::Small, |config| {
        remote_on(config);
        no_automatic_snapshots(config);
        configure(config);
    })
    .await;
    let addr = listening(&daemon).await;
    let fingerprint = fingerprint_of(&daemon).await;
    (daemon, repo, addr, fingerprint)
}

// R4.01 PR 1 test 6: ResetStorePosition is ADMIN, so the remote gate refuses
// it to every token, naming the method and its access, before the handler
// can answer NOT_IMPLEMENTED.
#[tokio::test(flavor = "multi_thread")]
async fn reset_store_position_is_refused_remotely() {
    let (daemon, addr, fingerprint) = daemon_with(|_| {}).await;
    for scope in [RemoteScope::Read, RemoteScope::Write] {
        let secret = token(&daemon, &format!("t{}", scope as i32), scope).await;
        let remote = connect(addr, &fingerprint, &secret).await;
        let error = remote
            .reset_store_position(v1::ResetStorePositionRequest {
                repo: String::new(),
                remote: String::new(),
            })
            .await
            .unwrap_err();
        assert_eq!(
            reason(&error),
            reef_api::error::REMOTE_ACCESS_DENIED,
            "{scope:?}"
        );
        assert_eq!(meta(&error, "access"), "admin", "{scope:?}");
        assert_eq!(
            meta(&error, "method"),
            "/reef.api.v1.RepositoryService/ResetStorePosition",
            "{scope:?}"
        );
    }
    daemon.stop().await;
}

// R2.08 9.
#[tokio::test(flavor = "multi_thread")]
async fn field_and_ownership_rules() {
    let (daemon, repo, addr, fingerprint) = remote_repo().await;
    let mine = connect(
        addr,
        &fingerprint,
        &token(&daemon, "mine", RemoteScope::Write).await,
    )
    .await;
    let theirs = connect(
        addr,
        &fingerprint,
        &token(&daemon, "theirs", RemoteScope::Write).await,
    )
    .await;
    let error = mine
        .create_workspace(CreateWorkspaceRequest {
            repo: repo.id.clone(),
            owner: "remote".to_owned(),
            path: "/tmp/anywhere".to_owned(),
            ..CreateWorkspaceRequest::default()
        })
        .await
        .unwrap_err();
    assert_eq!(reason(&error), reef_api::error::REMOTE_ACCESS_DENIED);
    assert_eq!(meta(&error, "field"), "path");
    assert!(
        daemon
            .client
            .list_workspaces(v1::ListWorkspacesRequest::default())
            .await
            .unwrap()
            .is_empty(),
        "a refused create made a workspace"
    );

    let ws = create(&mine, &repo).await;
    let tokens = daemon.client.list_remote_tokens_all(false).await.unwrap();
    let mine_id = &tokens.iter().find(|t| t.name == "mine").unwrap().id;
    assert_eq!(&ws.remote_token_id, mine_id);
    let local = create(&daemon.client, &repo).await;
    assert!(local.remote_token_id.is_empty(), "{local:?}");
    let lease = ws.lease.as_ref().unwrap().id.clone();
    // Another token's, and the socket's: refused.
    for (client, workspace) in [(&theirs, &ws), (&mine, &local)] {
        let error = client
            .release_workspace("", &workspace.id, false, false)
            .await
            .unwrap_err();
        assert_eq!(reason(&error), reef_api::error::REMOTE_WORKSPACE_NOT_OWNED);
        assert_eq!(meta(&error, "workspace"), workspace.id);
    }
    let error = theirs.renew_lease("", &ws.id, &lease).await.unwrap_err();
    assert_eq!(reason(&error), reef_api::error::REMOTE_WORKSPACE_NOT_OWNED);
    let error = theirs
        .move_workspace(MoveWorkspaceRequest {
            workspace: ws.id.clone(),
            ..MoveWorkspaceRequest::default()
        })
        .await
        .unwrap_err();
    assert_eq!(reason(&error), reef_api::error::REMOTE_WORKSPACE_NOT_OWNED);
    // A snapshot of anyone's is a READ-like write.
    theirs.snapshot_workspace("", &local.id, "").await.unwrap();
    // Its own: renewed and released.
    mine.renew_lease("", &ws.id, &lease).await.unwrap();
    mine.release_workspace("", &ws.id, false, false)
        .await
        .unwrap();
    // The socket releases anything.
    let other = create(&mine, &repo).await;
    daemon
        .client
        .release_workspace("", &other.id, false, false)
        .await
        .unwrap();
}

// R2.08 10.
#[tokio::test(flavor = "multi_thread")]
async fn operations_name_the_token() {
    let (daemon, repo, addr, fingerprint) = remote_repo().await;
    let secret = token(&daemon, "laptop", RemoteScope::Write).await;
    let remote = connect(addr, &fingerprint, &secret).await;
    let ws = create(&remote, &repo).await;
    let describe = |client: &Client, text: &str| {
        let request = DescribeChangeRequest {
            workspace: ws.id.clone(),
            revision: "@".to_owned(),
            description: text.to_owned(),
            ..DescribeChangeRequest::default()
        };
        let client = client.clone();
        async move {
            client
                .describe_change(request)
                .await
                .unwrap()
                .operation
                .unwrap()
        }
    };
    let op = describe(&remote, "remote one").await;
    let token_id = daemon.client.list_remote_tokens_all(false).await.unwrap()[0]
        .id
        .clone();
    let caller = op.remote.clone().unwrap();
    assert_eq!(caller.token_id, token_id);
    assert_eq!(caller.token_name, "laptop");
    assert_eq!(op.agent, "laptop");
    assert_eq!(op.attributes["reef.remote-token"], token_id);
    assert_eq!(op.attributes["reef.remote-token-name"], "laptop");
    assert_eq!(op.attributes["reef.agent"], "laptop");
    // With an agent: the agent is named, the token still recorded.
    let planner = remote.clone().with_agent("planner").unwrap();
    let op = describe(&planner, "remote two").await;
    assert_eq!(op.agent, "planner");
    assert_eq!(op.remote.unwrap().token_id, token_id);
    // Over the socket: no token.
    let op = describe(&daemon.client, "local").await;
    assert!(op.remote.is_none());
    assert!(!op.attributes.contains_key("reef.remote-token"));
    // A forged header changes nothing.
    let op = describe(&remote, "remote three").await;
    assert_eq!(op.remote.unwrap().token_name, "laptop");
    // The create's own operation names it too.
    let ops = daemon
        .client
        .list_operations_limited(
            v1::ListOperationsRequest {
                repo: repo.id.clone(),
                ..v1::ListOperationsRequest::default()
            },
            50,
        )
        .await
        .unwrap();
    let created = ops
        .items
        .iter()
        .find(|op| op.kind == i32::from(v1::OperationKind::CreateWorkspace))
        .unwrap();
    assert_eq!(created.remote.as_ref().unwrap().token_id, token_id);
}

// ---- 12 to 18: tokens' life and limits ----

// R2.08 12.
#[tokio::test(flavor = "multi_thread")]
async fn rotation() {
    let (daemon, addr, fingerprint) = daemon_with(|_| {}).await;
    let old = token(&daemon, "laptop", RemoteScope::Read).await;
    let rotated = daemon
        .client
        .rotate_remote_token("laptop", Duration::ZERO)
        .await
        .unwrap();
    let call = |secret: String| {
        let fingerprint = fingerprint.clone();
        async move {
            connect(addr, &fingerprint, &secret)
                .await
                .daemon_status(true)
                .await
        }
    };
    call(rotated.secret.clone()).await.unwrap();
    call(old).await.unwrap_err();
    let again = daemon
        .client
        .rotate_remote_token("laptop", Duration::from_millis(300))
        .await
        .unwrap();
    call(rotated.secret.clone()).await.unwrap();
    call(again.secret.clone()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    call(rotated.secret).await.unwrap_err();
    call(again.secret).await.unwrap();
    let token = again.token.unwrap();
    assert_eq!(token.name, "laptop");
    assert_eq!(token.scope, i32::from(RemoteScope::Read));
    assert!(token.rotated_at.is_some());
}

// R2.08 13.
#[tokio::test(flavor = "multi_thread")]
async fn revocation_ends_streams() {
    let (daemon, repo, addr, fingerprint) = remote_repo().await;
    let doomed = connect(
        addr,
        &fingerprint,
        &token(&daemon, "doomed", RemoteScope::Read).await,
    )
    .await;
    let kept = connect(
        addr,
        &fingerprint,
        &token(&daemon, "kept", RemoteScope::Read).await,
    )
    .await;
    let subscribe = |client: &Client| {
        let client = client.clone();
        let repo = repo.id.clone();
        async move {
            client
                .subscribe_operations(SubscribeOperationsRequest {
                    repos: vec![repo],
                    ..SubscribeOperationsRequest::default()
                })
                .await
                .unwrap()
        }
    };
    let mut doomed_stream = subscribe(&doomed).await;
    let mut kept_stream = subscribe(&kept).await;
    let revoked_at = Instant::now();
    daemon.client.revoke_remote_token("doomed").await.unwrap();
    let ended = tokio::time::timeout(3 * SECOND, async {
        loop {
            match doomed_stream.message().await {
                Ok(Some(_)) => {}
                Ok(None) => panic!("the stream ended without a status"),
                Err(status) => return status,
            }
        }
    })
    .await
    .expect("the revoked stream never ended");
    assert!(revoked_at.elapsed() < 2 * SECOND);
    let detail = reef_api::error::detail(&ended).unwrap();
    assert_eq!(detail.reason, reef_api::error::REMOTE_TOKEN_INVALID);
    assert_eq!(detail.metadata["state"], "revoked");
    // The other token's stream still delivers.
    let ws = create(&daemon.client, &repo).await;
    let frame = tokio::time::timeout(5 * SECOND, kept_stream.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        !frame.operations.is_empty() || !frame.head_operation_ids.is_empty(),
        "{ws:?}"
    );
    let error = doomed.daemon_status(true).await.unwrap_err();
    assert_eq!(meta(&error, "state"), "revoked");
}

// Review: a rotation ends the streams opened with the old secret, which
// resume with whichever secret their client holds.
#[tokio::test(flavor = "multi_thread")]
async fn rotation_ends_streams() {
    let (daemon, repo, addr, fingerprint) = remote_repo().await;
    let old = token(&daemon, "laptop", RemoteScope::Read).await;
    let client = connect(addr, &fingerprint, &old).await;
    let mut stream = client
        .subscribe_operations(SubscribeOperationsRequest {
            repos: vec![repo.id.clone()],
            ..SubscribeOperationsRequest::default()
        })
        .await
        .unwrap();
    daemon
        .client
        .rotate_remote_token("laptop", Duration::ZERO)
        .await
        .unwrap();
    let ended = tokio::time::timeout(3 * SECOND, async {
        loop {
            match stream.message().await {
                Ok(Some(_)) => {}
                Ok(None) => panic!("ended without a status"),
                Err(status) => return status,
            }
        }
    })
    .await
    .expect("the old secret's stream outlived the rotation");
    let detail = reef_api::error::detail(&ended).unwrap();
    assert_eq!(detail.metadata["state"], "unknown");
}

// R2.08 14.
#[tokio::test(flavor = "multi_thread")]
async fn token_lifecycle_rpcs() {
    let (daemon, addr, fingerprint) = daemon_with(|config| {
        config.remote_limits.max_tokens = 2;
        config.remote_limits.last_used_flush = Duration::from_millis(50);
    })
    .await;
    let created = daemon
        .client
        .create_remote_token("laptop", RemoteScope::Write, None)
        .await
        .unwrap();
    let secret = &created.secret;
    let parts: Vec<&str> = secret.splitn(3, '_').collect();
    assert_eq!(parts[0], "reef");
    assert_eq!(parts[1].len(), 16);
    assert_eq!(secret.len(), 65);
    let token = created.token.unwrap();
    assert!(token.expires_at.is_none(), "never");
    // Only the digest is stored.
    let db = std::fs::read(daemon.state_dir().join("reef.sqlite3")).unwrap();
    let raw = &secret[22..];
    assert!(!db.windows(raw.len()).any(|window| window == raw.as_bytes()));
    for (name, expected) in [
        ("Laptop", reef_api::error::INVALID_REMOTE_TOKEN_NAME),
        ("laptop", reef_api::error::REMOTE_TOKEN_EXISTS),
    ] {
        let error = daemon
            .client
            .create_remote_token(name, RemoteScope::Read, None)
            .await
            .unwrap_err();
        assert_eq!(reason(&error), expected, "{name}");
    }
    let defaults = daemon
        .client
        .create_remote_token(
            "phone",
            RemoteScope::Unspecified,
            Some(Duration::from_hours(720)),
        )
        .await
        .unwrap()
        .token
        .unwrap();
    assert_eq!(defaults.scope, i32::from(RemoteScope::Read));
    let error = daemon
        .client
        .create_remote_token("third", RemoteScope::Read, None)
        .await
        .unwrap_err();
    assert_eq!(reason(&error), reef_api::error::TOO_MANY_REMOTE_TOKENS);
    for error in [
        daemon.client.revoke_remote_token("nope").await.unwrap_err(),
        daemon
            .client
            .rotate_remote_token("nope", Duration::ZERO)
            .await
            .unwrap_err(),
    ] {
        assert_eq!(reason(&error), reef_api::error::REMOTE_TOKEN_NOT_FOUND);
    }
    // Last use.
    connect(addr, &fingerprint, secret)
        .await
        .daemon_status(true)
        .await
        .unwrap();
    let listed = daemon.client.list_remote_tokens_all(false).await.unwrap();
    assert_eq!(listed.len(), 2);
    let laptop = listed.iter().find(|t| t.name == "laptop").unwrap();
    assert!(laptop.last_used_at.is_some());
    assert!(laptop.last_used_from.starts_with("127.0.0.1:"));
    daemon.client.revoke_remote_token("phone").await.unwrap();
    assert_eq!(
        daemon
            .client
            .list_remote_tokens_all(false)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        daemon
            .client
            .list_remote_tokens_all(true)
            .await
            .unwrap()
            .len(),
        2
    );
    // Revoked: the name is free and counts no more.
    daemon
        .client
        .create_remote_token("phone", RemoteScope::Read, None)
        .await
        .unwrap();
}

// R2.08 15.
#[tokio::test(flavor = "multi_thread")]
async fn backoff() {
    let (daemon, addr, fingerprint) = daemon_with(|config| {
        config.remote_limits.failures_before_backoff = 3;
        config.remote_limits.backoff = Duration::from_millis(400);
    })
    .await;
    let good = token(&daemon, "laptop", RemoteScope::Read).await;
    let bad = connect(addr, &fingerprint, "reef_bad").await;
    for _ in 0..3 {
        bad.daemon_status(true).await.unwrap_err();
    }
    // In backoff: closed before TLS, whatever the token.
    let error = Client::connect_remote(&target(addr, Some(&fingerprint), Some(&good)))
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            ClientError::RemoteConnect { .. } | ClientError::RemoteTls { .. }
        ),
        "{error:?}"
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    connect(addr, &fingerprint, &good)
        .await
        .daemon_status(true)
        .await
        .unwrap();
}

// R2.08 16.
#[tokio::test(flavor = "multi_thread")]
async fn connection_limits() {
    let (_daemon, addr, _) = daemon_with(|config| {
        config.remote_limits.max_connections_per_address = 2;
        config.remote_limits.max_handshakes = 1;
        config.remote_limits.handshake_timeout = Duration::from_millis(300);
    })
    .await;
    // A silent connection holds the only handshake slot until its timeout.
    let _silent = TcpStream::connect(addr).await.unwrap();
    let started = Instant::now();
    let first = tls(addr, b"http/1.1").await.unwrap();
    assert!(
        started.elapsed() >= Duration::from_millis(200),
        "{:?}",
        started.elapsed()
    );
    // The silent one is gone; one more fits, and a third is closed.
    let _second = tls(addr, b"http/1.1").await.unwrap();
    let third = tokio::time::timeout(5 * SECOND, tls(addr, b"http/1.1"))
        .await
        .unwrap();
    assert!(third.is_err());
    drop(first);
}

// R2.08 17.
#[tokio::test(flavor = "multi_thread")]
async fn per_token_limits() {
    let (daemon, repo, addr, fingerprint) = remote_repo().await;
    daemon.handle.state().remote.tokens();
    let limited = daemon_limits_token(&daemon, "limited").await;
    let other = daemon_limits_token(&daemon, "other").await;
    let client = connect(addr, &fingerprint, &limited).await;
    let subscribe = |client: Client| {
        let repo = repo.id.clone();
        async move {
            client
                .subscribe_operations(SubscribeOperationsRequest {
                    repos: vec![repo],
                    ..SubscribeOperationsRequest::default()
                })
                .await
        }
    };
    let mut streams = Vec::new();
    for _ in 0..16 {
        streams.push(subscribe(client.clone()).await.unwrap());
    }
    let error = subscribe(client.clone()).await.unwrap_err();
    assert_eq!(reason(&error), reef_api::error::REMOTE_BUSY);
    assert_eq!(meta(&error, "limit"), "streams");
    let other = connect(addr, &fingerprint, &other).await;
    subscribe(other).await.unwrap();
    drop(streams);
    tokio::time::sleep(Duration::from_millis(200)).await;
    subscribe(client).await.unwrap();
}

async fn daemon_limits_token(daemon: &TestDaemon, name: &str) -> String {
    token(daemon, name, RemoteScope::Read).await
}

/// #592: a create that a client resets while its base step runs keeps the
/// token's request slot until the base work ends, so a second request is
/// refused meanwhile. The base step is held deterministically, and keeps
/// running after the reset as a base checkout already running does (#188).
#[tokio::test(flavor = "multi_thread")]
async fn reset_create_counts_until_its_base_ends() {
    let (daemon, repo, addr, fingerprint) = remote_repo_with(|config| {
        config.remote_limits.max_requests_per_token = 1;
        config.presence.progress_after = Duration::ZERO;
    })
    .await;
    let secret = token(&daemon, "limited", RemoteScope::Write).await;
    let remote = connect(addr, &fingerprint, &secret).await;
    // Presence over the socket, so the subscription takes none of the
    // remote token's one slot.
    let mut presence = daemon
        .client
        .subscribe_presence(SubscribePresenceRequest {
            repos: vec![repo.id.clone()],
            kinds: vec![PresenceKind::Progress.into()],
            ..SubscribePresenceRequest::default()
        })
        .await
        .unwrap();
    let hold = hold_creates(CreateHold::InBase).await;
    let gone = base_caller_gone();
    let mut create = Box::pin(remote.create_workspace(CreateWorkspaceRequest {
        repo: repo.id.clone(),
        owner: "remote-test".to_owned(),
        ..CreateWorkspaceRequest::default()
    }));
    let bound = Duration::from_secs(120);
    tokio::time::timeout(bound, async {
        loop {
            tokio::select! {
                result = &mut create => {
                    panic!("the create finished while held in its base: {result:?}");
                }
                frame = presence.message() => {
                    let frame = frame.expect("no error").expect("the stream is open");
                    if frame
                        .events
                        .iter()
                        .filter(|event| !event.ended)
                        .filter_map(|event| event.presence.as_ref())
                        .any(|entry| {
                            entry.repo_id == repo.id
                                && entry
                                    .progress
                                    .as_ref()
                                    .is_some_and(|progress| progress.phase == "base")
                        })
                    {
                        break;
                    }
                }
            }
        }
    })
    .await
    .expect("the create never reached its base step");
    // Reset the stream, as a client giving up does, and wait until the
    // create's task has seen its caller go while the base is still held.
    drop(create);
    tokio::time::timeout(bound, gone)
        .await
        .expect("the create's task never saw its caller give up");
    let error = remote
        .list_workspaces(v1::ListWorkspacesRequest::default())
        .await
        .unwrap_err();
    assert_eq!(reason(&error), reef_api::error::REMOTE_BUSY);
    assert_eq!(meta(&error, "limit"), "requests");
    // Let the base step finish; the abandoned create ends and frees the
    // slot.
    drop(hold);
    tokio::time::timeout(bound, async {
        loop {
            match remote
                .list_workspaces(v1::ListWorkspacesRequest::default())
                .await
            {
                Ok(_) => break,
                Err(error) if reason(&error) == reef_api::error::REMOTE_BUSY => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(error) => panic!("the next request failed: {error:?}"),
            }
        }
    })
    .await
    .expect("the token's slot was never freed");
}

/// #614: a rewrite that a client resets while it runs in its own spawned
/// task keeps the token's request slot until the rewrite ends, so a second
/// request is refused meanwhile. The rewrite is held deterministically.
#[tokio::test(flavor = "multi_thread")]
async fn reset_describe_counts_until_its_rewrite_ends() {
    let (daemon, repo, addr, fingerprint) = remote_repo_with(|config| {
        config.remote_limits.max_requests_per_token = 1;
    })
    .await;
    // A workspace for the remote describe to rewrite; the local socket takes
    // no remote token's slot.
    let workspace = create(&daemon.client, &repo).await;
    let secret = token(&daemon, "limited", RemoteScope::Write).await;
    let remote = connect(addr, &fingerprint, &secret).await;
    let hold = hold_rewrites().await;
    let gone = rewrite_caller_gone();
    let mut describe = Box::pin(remote.describe_change(DescribeChangeRequest {
        workspace: workspace.id.clone(),
        revision: "@".to_owned(),
        description: "held rewrite".to_owned(),
        ..DescribeChangeRequest::default()
    }));
    let bound = Duration::from_secs(120);
    tokio::time::timeout(bound, async {
        tokio::select! {
            result = &mut describe => {
                panic!("the describe finished while held in its rewrite: {result:?}");
            }
            () = rewrite_reached() => {}
        }
    })
    .await
    .expect("the describe never reached its rewrite");
    // Reset the stream, as a client giving up does, and wait until the
    // handler's future has been dropped while the rewrite is still held.
    drop(describe);
    tokio::time::timeout(bound, gone)
        .await
        .expect("the rewrite never saw its caller give up");
    let error = remote
        .list_workspaces(v1::ListWorkspacesRequest::default())
        .await
        .unwrap_err();
    assert_eq!(reason(&error), reef_api::error::REMOTE_BUSY);
    assert_eq!(meta(&error, "limit"), "requests");
    // Let the rewrite finish; it ends and frees the slot.
    drop(hold);
    tokio::time::timeout(bound, async {
        loop {
            match remote
                .list_workspaces(v1::ListWorkspacesRequest::default())
                .await
            {
                Ok(_) => break,
                Err(error) if reason(&error) == reef_api::error::REMOTE_BUSY => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(error) => panic!("the next request failed: {error:?}"),
            }
        }
    })
    .await
    .expect("the token's slot was never freed");
}

/// #614: the snapshot a describe takes before its rewrite also keeps the
/// token's request slot until it ends, so a reset while it is held still
/// refuses a second request. A full scan every read (`status_index` off)
/// reaches the held scan step deterministically.
#[tokio::test(flavor = "multi_thread")]
async fn reset_describe_counts_until_its_snapshot_ends() {
    let (daemon, repo, addr, fingerprint) = remote_repo_with(|config| {
        config.remote_limits.max_requests_per_token = 1;
        config.file.status_index.enabled = false;
    })
    .await;
    let workspace = create(&daemon.client, &repo).await;
    let secret = token(&daemon, "limited", RemoteScope::Write).await;
    let remote = connect(addr, &fingerprint, &secret).await;
    let scheduler = daemon.handle.state().manager.scheduler();
    let scans = scheduler.hold_scans().await;
    let gone = snapshot_caller_gone();
    let mut describe = Box::pin(remote.describe_change(DescribeChangeRequest {
        workspace: workspace.id.clone(),
        revision: "@".to_owned(),
        description: "held snapshot".to_owned(),
        ..DescribeChangeRequest::default()
    }));
    let bound = Duration::from_secs(120);
    tokio::time::timeout(bound, async {
        loop {
            tokio::select! {
                result = &mut describe => {
                    panic!("the describe finished while held in its snapshot: {result:?}");
                }
                () = tokio::time::sleep(Duration::from_millis(20)) => {}
            }
            if scheduler.held_scans() == 1 {
                break;
            }
        }
    })
    .await
    .expect("the describe never reached its snapshot");
    // Reset the stream, as a client giving up does, and wait until the
    // handler's future has been dropped while the snapshot is still held.
    drop(describe);
    tokio::time::timeout(bound, gone)
        .await
        .expect("the snapshot never saw its caller give up");
    let error = remote
        .list_workspaces(v1::ListWorkspacesRequest::default())
        .await
        .unwrap_err();
    assert_eq!(reason(&error), reef_api::error::REMOTE_BUSY);
    assert_eq!(meta(&error, "limit"), "requests");
    // Let the snapshot finish; the spawned task ends and frees the slot.
    drop(scans);
    tokio::time::timeout(bound, async {
        loop {
            match remote
                .list_workspaces(v1::ListWorkspacesRequest::default())
                .await
            {
                Ok(_) => break,
                Err(error) if reason(&error) == reef_api::error::REMOTE_BUSY => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(error) => panic!("the next request failed: {error:?}"),
            }
        }
    })
    .await
    .expect("the token's slot was never freed");
}

async fn wait_held_scan(scheduler: &reef_daemon::snapshot::Scheduler) {
    loop {
        if scheduler.held_scans() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A daemon that allows one request per token, and a remote client whose
/// write token owns a new workspace: the starting point of every reset test
/// below. A full scan every read (`status_index` off) reaches the held scan
/// step deterministically.
async fn limited_remote() -> (TestDaemon, SyntheticRepo, Client, v1::Workspace) {
    let (daemon, repo, addr, fingerprint) = remote_repo_with(|config| {
        config.remote_limits.max_requests_per_token = 1;
        config.file.status_index.enabled = false;
    })
    .await;
    let secret = token(&daemon, "limited", RemoteScope::Write).await;
    let remote = connect(addr, &fingerprint, &secret).await;
    let workspace = create(&remote, &repo).await;
    (daemon, repo, remote, workspace)
}

/// A reset request's held work keeps the token's one request slot until the
/// work ends (#614, #619). `request` reaches `reached` while `hold` is held,
/// the client drops it, and the next request is refused until `hold` drops
/// and the work ends.
async fn reset_holds_slot<F, T, R, G, H>(
    remote: &Client,
    bound: Duration,
    request: F,
    reached: R,
    gone: G,
    hold: H,
    what: &str,
) where
    F: Future<Output = Result<T, ClientError>>,
    T: std::fmt::Debug,
    R: Future<Output = ()>,
    G: Future<Output = ()>,
{
    let mut request = Box::pin(request);
    tokio::time::timeout(bound, async {
        tokio::select! {
            result = &mut request => {
                panic!("the {what} finished while held: {result:?}");
            }
            () = reached => {}
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the {what} never reached its held work"));
    drop(request);
    tokio::time::timeout(bound, gone)
        .await
        .unwrap_or_else(|_| panic!("the {what} never saw its caller give up"));
    let Err(error) = remote
        .list_workspaces(v1::ListWorkspacesRequest::default())
        .await
    else {
        panic!("a reset {what} freed the token's slot");
    };
    assert_eq!(reason(&error), reef_api::error::REMOTE_BUSY);
    assert_eq!(meta(&error, "limit"), "requests");
    drop(hold);
    tokio::time::timeout(bound, async {
        loop {
            match remote
                .list_workspaces(v1::ListWorkspacesRequest::default())
                .await
            {
                Ok(_) => break,
                Err(error) if reason(&error) == reef_api::error::REMOTE_BUSY => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(error) => panic!("the next request failed: {error:?}"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the token's slot was never freed after the {what}"));
}

/// #630: a release a client resets keeps the token's request slot until the
/// reclaim's final snapshot ends.
#[tokio::test(flavor = "multi_thread")]
async fn reset_release_counts_until_its_reclaim_ends() {
    let (daemon, repo, remote, workspace) = limited_remote().await;
    let scheduler = daemon.handle.state().manager.scheduler();
    let hold = scheduler.hold_scans().await;
    let gone = snapshot_caller_gone();
    reset_holds_slot(
        &remote,
        Duration::from_secs(120),
        remote.release_workspace(&repo.id, &workspace.id, true, false),
        wait_held_scan(scheduler),
        gone,
        hold,
        "release",
    )
    .await;
}

/// #619: a snapshot a client resets keeps the token's request slot until the
/// snapshot ends.
#[tokio::test(flavor = "multi_thread")]
async fn reset_snapshot_counts_until_its_snapshot_ends() {
    let (daemon, repo, remote, workspace) = limited_remote().await;
    let scheduler = daemon.handle.state().manager.scheduler();
    let hold = scheduler.hold_scans().await;
    let gone = snapshot_caller_gone();
    reset_holds_slot(
        &remote,
        Duration::from_secs(120),
        remote.snapshot_workspace(&repo.id, &workspace.id, "held snapshot"),
        wait_held_scan(scheduler),
        gone,
        hold,
        "snapshot",
    )
    .await;
}

/// #619: a move a client resets keeps the token's request slot until the
/// move's work ends.
#[tokio::test(flavor = "multi_thread")]
async fn reset_move_counts_until_its_move_ends() {
    let (daemon, repo, remote, workspace) = limited_remote().await;
    let scheduler = daemon.handle.state().manager.scheduler();
    let hold = scheduler.hold_scans().await;
    let gone = snapshot_caller_gone();
    reset_holds_slot(
        &remote,
        Duration::from_secs(120),
        remote.move_workspace(MoveWorkspaceRequest {
            repo: repo.id.clone(),
            workspace: workspace.id.clone(),
            ..MoveWorkspaceRequest::default()
        }),
        wait_held_scan(scheduler),
        gone,
        hold,
        "move",
    )
    .await;
}

/// #619: a comment a client resets keeps the token's request slot until the
/// spawned comment write ends.
#[tokio::test(flavor = "multi_thread")]
async fn reset_comment_counts_until_its_work_ends() {
    let (daemon, repo, remote, workspace) = limited_remote().await;
    let writes = &daemon.handle.state().comments.test_hold;
    let hold = writes.hold().await;
    let gone = writes.caller_gone();
    reset_holds_slot(
        &remote,
        Duration::from_secs(120),
        remote.create_comment(CreateCommentRequest {
            repo: repo.id.clone(),
            workspace: workspace.id.clone(),
            revision: "@".to_owned(),
            kind: v1::CommentKind::Note.into(),
            text: "held comment".to_owned(),
            skip_snapshot: true,
            ..CreateCommentRequest::default()
        }),
        writes.reached(),
        gone,
        hold,
        "comment",
    )
    .await;
}

/// #619: a transition a client resets keeps the token's request slot until
/// the spawned transition ends.
#[tokio::test(flavor = "multi_thread")]
async fn reset_transition_counts_until_its_work_ends() {
    let (_daemon, repo, remote, workspace) = limited_remote().await;
    let hold = hold_transitions().await;
    let gone = transition_caller_gone();
    reset_holds_slot(
        &remote,
        Duration::from_secs(120),
        remote.transition_change(TransitionChangeRequest {
            repo: repo.id.clone(),
            workspace: workspace.id.clone(),
            revision: "@".to_owned(),
            to: v1::LifecycleState::Proposed.into(),
            skip_snapshot: true,
            ..TransitionChangeRequest::default()
        }),
        transition_reached(),
        gone,
        hold,
        "transition",
    )
    .await;
}

/// #630: a reset instruction update keeps the token's request slot until its
/// spawned write ends.
#[tokio::test(flavor = "multi_thread")]
async fn reset_update_counts_until_its_work_ends() {
    let (daemon, repo, remote, _workspace) = limited_remote().await;
    let writes = &daemon.handle.state().comments.test_hold;
    let hold = writes.hold().await;
    let gone = writes.caller_gone();
    reset_holds_slot(
        &remote,
        Duration::from_secs(120),
        remote.update_instruction(v1::UpdateInstructionRequest {
            repo: repo.id.clone(),
            id: "nope".to_owned(),
            to: v1::InstructionState::Running.into(),
            ..Default::default()
        }),
        writes.reached(),
        gone,
        hold,
        "update",
    )
    .await;
}

/// #630: a reset instruction claim keeps the token's request slot until its
/// spawned write ends.
#[tokio::test(flavor = "multi_thread")]
async fn reset_claim_counts_until_its_work_ends() {
    let (daemon, repo, remote, workspace) = limited_remote().await;
    let writes = &daemon.handle.state().comments.test_hold;
    let hold = writes.hold().await;
    let gone = writes.caller_gone();
    reset_holds_slot(
        &remote,
        Duration::from_secs(120),
        remote.claim_instruction(v1::ClaimInstructionRequest {
            repo: repo.id.clone(),
            workspace: workspace.id.clone(),
            ..Default::default()
        }),
        writes.reached(),
        gone,
        hold,
        "claim",
    )
    .await;
}

/// #630: a reset help withdrawal keeps the token's request slot until its
/// spawned write ends.
#[tokio::test(flavor = "multi_thread")]
async fn reset_withdraw_counts_until_its_work_ends() {
    let (daemon, repo, remote, _workspace) = limited_remote().await;
    let writes = &daemon.handle.state().comments.test_hold;
    let hold = writes.hold().await;
    let gone = writes.caller_gone();
    reset_holds_slot(
        &remote,
        Duration::from_secs(120),
        remote.withdraw_help_request(v1::WithdrawHelpRequestRequest {
            repo: repo.id.clone(),
            id: "nope".to_owned(),
            ..Default::default()
        }),
        writes.reached(),
        gone,
        hold,
        "withdraw",
    )
    .await;
}

/// #630: `CreateComment`'s snapshot before the write keeps the token's
/// request slot until the snapshot ends.
#[tokio::test(flavor = "multi_thread")]
async fn reset_comment_snapshot_counts_until_its_snapshot_ends() {
    let (daemon, repo, remote, workspace) = limited_remote().await;
    std::fs::write(std::path::Path::new(&workspace.path).join("probe.txt"), "x").unwrap();
    let scheduler = daemon.handle.state().manager.scheduler();
    let hold = scheduler.hold_scans().await;
    let gone = snapshot_caller_gone();
    reset_holds_slot(
        &remote,
        Duration::from_secs(120),
        remote.create_comment(CreateCommentRequest {
            repo: repo.id.clone(),
            workspace: workspace.id.clone(),
            revision: "@".to_owned(),
            kind: v1::CommentKind::Note.into(),
            text: "held comment".to_owned(),
            ..CreateCommentRequest::default()
        }),
        wait_held_scan(scheduler),
        gone,
        hold,
        "comment snapshot",
    )
    .await;
}

/// #630: a move's `new_on` snapshot keeps the token's request slot until the
/// snapshot ends.
#[tokio::test(flavor = "multi_thread")]
async fn reset_move_new_on_counts_until_its_snapshot_ends() {
    let (daemon, repo, remote, workspace) = limited_remote().await;
    std::fs::write(std::path::Path::new(&workspace.path).join("probe.txt"), "x").unwrap();
    let scheduler = daemon.handle.state().manager.scheduler();
    let hold = scheduler.hold_scans().await;
    let gone = snapshot_caller_gone();
    reset_holds_slot(
        &remote,
        Duration::from_secs(120),
        remote.move_workspace(MoveWorkspaceRequest {
            repo: repo.id.clone(),
            workspace: workspace.id.clone(),
            target: Some(v1::move_workspace_request::Target::NewOn("@-".into())),
            ..MoveWorkspaceRequest::default()
        }),
        wait_held_scan(scheduler),
        gone,
        hold,
        "move new_on snapshot",
    )
    .await;
}

/// Pauses whoever takes `lock` next, until the returned guard drops: the
/// receiver says one is there.
async fn pause_artifact_lock(
    lock: &ArtifactLock,
) -> (
    tokio::sync::mpsc::Receiver<()>,
    tokio::sync::OwnedRwLockWriteGuard<()>,
) {
    let gate = Arc::new(tokio::sync::RwLock::new(()));
    let hold = Arc::clone(&gate).write_owned().await;
    let (arrived, reached) = tokio::sync::mpsc::channel(1);
    lock.set_hook(Some(Arc::new(move |_| {
        let (arrived, gate) = (arrived.clone(), Arc::clone(&gate));
        Box::pin(async move {
            let _ = arrived.try_send(());
            drop(gate.read().await);
        })
    })));
    (reached, hold)
}

/// A repository's artifact of a few bytes, stored: its digest and size.
async fn stored_artifact(daemon: &TestDaemon, repo: &SyntheticRepo) -> (String, u64) {
    let data = b"check output".to_vec();
    let sha = reef_evidence::sha256_hex(&data);
    let size = u64::try_from(data.len()).unwrap();
    let stored = daemon
        .client
        .upload_artifact(UploadArtifactRequest {
            repo: repo.id.clone(),
            sha256: sha.clone(),
            size,
            offset: 0,
            data,
        })
        .await
        .unwrap();
    assert!(stored.created);
    (sha, size)
}

/// #768: an upload a client resets keeps the token's request slot until the
/// upload's task ends.
#[tokio::test(flavor = "multi_thread")]
async fn reset_upload_counts_until_its_task_ends() {
    let (daemon, repo, remote, _) = limited_remote().await;
    let (sha, size) = stored_artifact(&daemon, &repo).await;
    let lock = daemon
        .handle
        .state()
        .artifacts
        .lock(repo.id.parse().unwrap());
    let (mut reached, hold) = pause_artifact_lock(&lock).await;
    reset_holds_slot(
        &remote,
        Duration::from_secs(120),
        remote.upload_artifact(UploadArtifactRequest {
            repo: repo.id.clone(),
            sha256: sha,
            size,
            offset: 0,
            data: Vec::new(),
        }),
        async { reached.recv().await.unwrap() },
        // Nothing signals this reset; long enough for it to arrive.
        tokio::time::sleep(SECOND),
        hold,
        "upload",
    )
    .await;
}

/// #768: a read a client resets while the damaged artifact is being dropped
/// keeps the token's request slot until that ends.
#[tokio::test(flavor = "multi_thread")]
async fn reset_damaged_read_counts_until_its_quarantine_ends() {
    let (daemon, repo, remote, _) = limited_remote().await;
    let (sha, size) = stored_artifact(&daemon, &repo).await;
    let repo_id = repo.id.parse().unwrap();
    let artifacts = &daemon.handle.state().artifacts;
    let file = artifacts
        .dir(repo_id)
        .join("sha256")
        .join(&sha[..2])
        .join(&sha[2..]);
    std::fs::remove_file(&file).unwrap();
    std::fs::write(&file, vec![0; usize::try_from(size).unwrap()]).unwrap();
    let lock = artifacts.lock(repo_id);
    let (mut reached, hold) = pause_artifact_lock(&lock).await;
    reset_holds_slot(
        &remote,
        Duration::from_secs(120),
        async {
            let mut stream = remote.read_artifact(&repo.id, &sha, 0, 0).await?;
            while stream.message().await?.is_some() {}
            Ok(())
        },
        async { reached.recv().await.unwrap() },
        // Nothing signals this reset; long enough for it to arrive.
        tokio::time::sleep(SECOND),
        hold,
        "read",
    )
    .await;
}

// ---- 19 to 22: the web UI, the socket, binding, shutdown ----

const HEADERS: &[&str] = &[
    "content-security-policy",
    "x-content-type-options",
    "referrer-policy",
    "x-frame-options",
    "cross-origin-opener-policy",
    "cross-origin-resource-policy",
    "permissions-policy",
];

// R2.08 19.
#[tokio::test(flavor = "multi_thread")]
#[expect(clippy::too_many_lines, reason = "one scenario, in its order")]
async fn web_ui_over_remote() {
    let (daemon, addr, _) = daemon_with(|_| {}).await;
    let secret = token(&daemon, "browser", RemoteScope::Read).await;
    let port = addr.port();
    let host = format!("localhost:{port}");
    for h2 in [false, true] {
        let (parts, _, _) = send(addr, h2, request(Method::GET, &host, "/", &[], Vec::new())).await;
        assert_eq!(parts.status, StatusCode::OK, "h2 {h2}");
        for name in HEADERS {
            assert!(parts.headers.contains_key(*name), "{name}");
        }
        assert!(!parts.headers.contains_key("strict-transport-security"));
        assert!(
            !parts
                .headers
                .keys()
                .any(|name| name.as_str().starts_with("access-control-"))
        );
    }
    for (authority, status) in [
        (format!("127.0.0.1:{port}"), StatusCode::OK),
        (format!("LOCALHOST:{port}"), StatusCode::OK),
        (
            format!("evil.example:{port}"),
            StatusCode::MISDIRECTED_REQUEST,
        ),
    ] {
        let (parts, _, _) = send(
            addr,
            false,
            request(Method::GET, &authority, "/", &[], Vec::new()),
        )
        .await;
        assert_eq!(parts.status, status, "{authority}");
    }
    let call = |origin: Option<String>| {
        let secret = secret.clone();
        let host = host.clone();
        async move {
            let bearer = format!("Bearer {secret}");
            let mut headers = vec![
                ("content-type", "application/grpc-web+proto"),
                ("authorization", bearer.as_str()),
            ];
            let origin = origin.unwrap_or_default();
            if !origin.is_empty() {
                headers.push(("origin", origin.as_str()));
            }
            send(
                addr,
                false,
                request(
                    Method::POST,
                    &host,
                    "/reef.api.v1.DaemonService/GetDaemonStatus",
                    &headers,
                    frame(&GetDaemonStatusRequest {
                        skip_backends: true,
                    }),
                ),
            )
            .await
        }
    };
    let (parts, body, _) = call(Some(format!("https://localhost:{port}"))).await;
    assert_eq!(parts.status, StatusCode::OK);
    assert!(!body.is_empty());
    for origin in [
        format!("http://localhost:{port}"),
        "https://evil.example".to_owned(),
    ] {
        let (parts, _, _) = call(Some(origin.clone())).await;
        assert_eq!(parts.status, StatusCode::FORBIDDEN, "{origin}");
    }
    // A refusal over gRPC-web is a trailers-only gRPC-web answer.
    let (parts, _, _) = send(
        addr,
        false,
        request(
            Method::POST,
            &host,
            "/reef.api.v1.DaemonService/GetDaemonStatus",
            &[("content-type", "application/grpc-web+proto")],
            frame(&GetDaemonStatusRequest::default()),
        ),
    )
    .await;
    assert_eq!(parts.headers["content-type"], "application/grpc-web+proto");
    assert_eq!(
        reason_in(&parts.headers),
        reef_api::error::REMOTE_TOKEN_INVALID
    );
    // Text mode is refused.
    let (parts, _, _) = send(
        addr,
        false,
        request(
            Method::POST,
            &host,
            "/reef.api.v1.DaemonService/GetDaemonStatus",
            &[("content-type", "application/grpc-web-text")],
            Vec::new(),
        ),
    )
    .await;
    assert_eq!(parts.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

// R2.08 20.
#[tokio::test(flavor = "multi_thread")]
async fn socket_unaffected() {
    let (daemon, addr, fingerprint) = daemon_with(|_| {}).await;
    // The socket needs no token, and still mints web sessions.
    daemon.client.daemon_status(true).await.unwrap();
    let session = daemon.client.create_web_session(false, "").await.unwrap();
    let session_token = session.session_url.split_once("#session=").unwrap().1;
    // A web session's token is not a remote token.
    let error = connect(addr, &fingerprint, session_token)
        .await
        .daemon_status(true)
        .await
        .unwrap_err();
    assert_eq!(reason(&error), reef_api::error::REMOTE_TOKEN_INVALID);
    // And a remote token is no web session.
    let secret = token(&daemon, "laptop", RemoteScope::Read).await;
    let web = session
        .url
        .trim_start_matches("http://")
        .trim_end_matches('/');
    let response = hyper_util::client::legacy::Client::builder(TokioExecutor::new())
        .build::<_, Full<Bytes>>(web_connector())
        .request(
            http::Request::builder()
                .method(Method::POST)
                .uri(format!(
                    "http://{web}/reef.api.v1.DaemonService/GetDaemonStatus"
                ))
                .header("content-type", "application/grpc-web+proto")
                .header("authorization", format!("Bearer {secret}"))
                .body(Full::new(Bytes::from(frame(
                    &GetDaemonStatusRequest::default(),
                ))))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        reason_in(response.headers()),
        reef_api::error::WEB_SESSION_INVALID
    );
}

// R2.08 21.
#[tokio::test(flavor = "multi_thread")]
async fn bind_failure_retries() {
    let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = held.local_addr().unwrap().port();
    let daemon = TestDaemon::start_with(|config| {
        remote_on(config);
        config.file.remote.listen = format!("127.0.0.1:{port}");
        config.remote_limits.bind_retry = Duration::from_millis(50);
        config.remote_limits.bind_retry_max = Duration::from_millis(100);
    })
    .await;
    let deadline = Instant::now() + 5 * SECOND;
    let status = loop {
        let status = remote_status(&daemon).await;
        if status.state == i32::from(RemoteListenerState::Failed) {
            break status;
        }
        assert!(Instant::now() < deadline, "{status:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(status.error.contains(&port.to_string()), "{status:?}");
    // The socket serves meanwhile.
    daemon.client.list_repositories().await.unwrap();
    drop(held);
    let addr = listening(&daemon).await;
    assert_eq!(addr.port(), port);
    let status = remote_status(&daemon).await;
    assert!(status.error.is_empty(), "{status:?}");
}

// R2.08 22.
#[tokio::test(flavor = "multi_thread")]
async fn shutdown() {
    let (daemon, repo, addr, fingerprint) = remote_repo().await;
    let remote = connect(
        addr,
        &fingerprint,
        &token(&daemon, "laptop", RemoteScope::Read).await,
    )
    .await;
    let mut stream = remote
        .subscribe_operations(SubscribeOperationsRequest {
            repos: vec![repo.id.clone()],
            ..SubscribeOperationsRequest::default()
        })
        .await
        .unwrap();
    let TestDaemon { handle, .. } = daemon;
    handle.shutdown();
    let ended = tokio::time::timeout(5 * SECOND, async {
        loop {
            match stream.message().await {
                Ok(Some(_)) => {}
                other => return other,
            }
        }
    })
    .await
    .expect("the stream outlived the daemon");
    assert!(ended.is_err() || matches!(ended, Ok(None)), "{ended:?}");
    handle.join().await.unwrap();
    assert!(TcpStream::connect(addr).await.is_err());
}

// Presence reported remotely names the token's agent.
#[tokio::test(flavor = "multi_thread")]
async fn presence_over_remote() {
    let (daemon, repo, addr, fingerprint) = remote_repo().await;
    let remote = connect(
        addr,
        &fingerprint,
        &token(&daemon, "laptop", RemoteScope::Write).await,
    )
    .await
    .with_agent("agent-1")
    .unwrap();
    let reported = remote
        .report_presence(ReportPresenceRequest {
            kind: PresenceKind::Activity.into(),
            agent: "agent-1".to_owned(),
            repo: repo.id.clone(),
            ..ReportPresenceRequest::default()
        })
        .await;
    assert!(reported.is_ok(), "{reported:?}");
}

/// A log sink for [`audit_log_and_no_secrets`].
#[derive(Clone, Default)]
struct Sink(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Sink {
    type Writer = Sink;

    fn make_writer(&'a self) -> Sink {
        self.clone()
    }
}

// R2.08 11 and 18: the audit lines, and no secret in any log line.
#[tokio::test(flavor = "multi_thread")]
#[expect(clippy::too_many_lines, reason = "one log, read once")]
async fn audit_log_and_no_secrets() {
    if !common::in_own_process() {
        return;
    }
    let sink = Sink::default();
    tracing_subscriber::fmt()
        .with_writer(sink.clone())
        .with_max_level(tracing::Level::DEBUG)
        .with_ansi(false)
        .init();
    let (daemon, repo, addr, fingerprint) = remote_repo_with(|config| {
        paired_at(config);
        config.remote_limits.backoff = Duration::from_millis(200);
        config.remote_limits.pairing_wrong_codes = 2;
    })
    .await;
    let read = token(&daemon, "reader", RemoteScope::Read).await;
    let write = token(&daemon, "writer", RemoteScope::Write).await;
    let rotated = daemon
        .client
        .rotate_remote_token("writer", Duration::from_secs(60))
        .await
        .unwrap()
        .secret;
    let writer = connect(addr, &fingerprint, &rotated).await;
    let ws = create(&writer, &repo).await;
    writer
        .report_presence(ReportPresenceRequest {
            kind: PresenceKind::Activity.into(),
            agent: "writer".to_owned(),
            repo: repo.id.clone(),
            activity: "testing".to_owned(),
            ..ReportPresenceRequest::default()
        })
        .await
        .unwrap();
    // A refused write, and token refusals from one address.
    let reader = connect(addr, &fingerprint, &read).await;
    reader.snapshot_workspace("", &ws.id, "").await.unwrap_err();
    let bad = connect(addr, &fingerprint, "reef_0000000000000000_x").await;
    for _ in 0..20 {
        bad.daemon_status(true).await.unwrap_err();
    }
    daemon.client.revoke_remote_token("reader").await.unwrap();
    // R3.40 7: a pairing, from an address not in backoff.
    tokio::time::sleep(Duration::from_millis(250)).await;
    let code = start_pairing(&daemon, "phone").await;
    redeem(addr, "ZZZZZZZZ").await.unwrap_err();
    let (paired, device) = redeem(addr, &code).await.unwrap();
    assert_eq!(redeem(addr, &code).await.unwrap_err(), PAIRING_CODE_INVALID);
    // One that takes its place, one that a token beat to the name, and
    // enough wrong codes to end the next.
    let code = start_pairing(&daemon, "phone").await;
    let (_, again) = redeem(addr, &code).await.unwrap();
    let code = start_pairing(&daemon, "taken").await;
    let taken = token(&daemon, "taken", RemoteScope::Read).await;
    redeem(addr, &code).await.unwrap_err();
    // A code whose request does not decode is used up, and says so; a device
    // elsewhere is refused, and logged.
    let code = start_pairing(&daemon, "garbled").await;
    let (_, _, trailers) = send(
        addr,
        true,
        request(
            Method::POST,
            AT_ORIGIN,
            REDEEM,
            &[
                ("content-type", "application/grpc"),
                ("te", "trailers"),
                ("authorization", &format!("Bearer reef_pair_{code}")),
            ],
            vec![0, 0, 0, 0, 2, 0xff, 0xff],
        ),
    )
    .await;
    drop(trailers);
    assert_eq!(redeem(addr, &code).await.unwrap_err(), PAIRING_CODE_INVALID);
    let headers = call_at(addr, "localhost:7470", STATUS, &again).await;
    assert_eq!(reason_in(&headers), reef_api::error::REMOTE_ORIGIN_CHANGED);
    start_pairing(&daemon, "tablet").await;
    redeem(addr, "ZZZZZZZZ").await.unwrap_err();
    redeem(addr, "ZZZZZZZZ").await.unwrap_err();
    let text = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
    let audit: Vec<&str> = text
        .lines()
        .filter(|line| line.contains("reef_daemon::remote::audit"))
        .collect();
    let has = |needle: &str| audit.iter().any(|line| line.contains(needle));
    assert!(has("remote write") && has("CreateWorkspace"), "{audit:#?}");
    assert!(has("ReportPresence"), "{audit:#?}");
    assert!(
        has("remote call refused") && has("SnapshotWorkspace"),
        "{audit:#?}"
    );
    for action in ["create", "rotate", "revoke"] {
        assert!(
            has(&format!("action=\"{action}\"")) || has(&format!("action={action}")),
            "{action}: {audit:#?}"
        );
    }
    assert!(has("code=Ok"), "{audit:#?}");
    // Twenty refusals from one address: the first logged, the tenth with
    // the backoff it starts (and the nine between counted), the rest closed
    // before TLS.
    let refused = audit
        .iter()
        .filter(|line| line.contains("remote token refused"))
        .count();
    assert_eq!(refused, 2, "{audit:#?}");
    assert!(has("refusal_count=9"), "{audit:#?}");
    assert!(has("remote address in backoff"), "{audit:#?}");
    assert!(has("pairing started") && has("device paired"), "{audit:#?}");
    assert!(has(&paired.id), "{audit:#?}");
    assert!(
        has(&format!("revoked_token_id=\"{}\"", paired.id)),
        "{audit:#?}"
    );
    assert!(has("pairing failed after its code was taken"), "{audit:#?}");
    assert!(
        audit
            .iter()
            .any(|line| line.contains("pairing code taken") && line.contains("garbled")),
        "{audit:#?}"
    );
    assert!(
        audit.iter().any(|line| line.contains("remote call refused")
            && line.contains("this device was paired at https://phone.test:7470")),
        "{audit:#?}"
    );
    assert!(has("every code waiting ended"), "{audit:#?}");
    for secret in [&read, &write, &rotated, &device, &again, &taken] {
        let raw = &secret[22..];
        assert!(!text.contains(raw), "a secret reached the log");
    }
    assert!(!text.contains(&code), "a pairing code reached the log");
    assert!(!text.contains("ZZZZZZZZ"), "a wrong code reached the log");
}

// #258, 15: a publish runs the user's git credentials, so no remote caller
// may ask for one (S-167); a `read` token is refused by its scope first.
#[tokio::test(flavor = "multi_thread")]
async fn publish_is_socket_only() {
    let (daemon, repo, addr, fingerprint) = remote_repo().await;
    let request = v1::PublishChangeRequest {
        repo: repo.id.clone(),
        revision: "default@".to_owned(),
        dry_run: true,
        ..v1::PublishChangeRequest::default()
    };
    let write = connect(
        addr,
        &fingerprint,
        &token(&daemon, "writer", RemoteScope::Write).await,
    )
    .await;
    let error = write.publish_change(request.clone()).await.unwrap_err();
    assert_eq!(reason(&error), reef_api::error::REMOTE_PUBLISH_DENIED);
    let read = connect(
        addr,
        &fingerprint,
        &token(&daemon, "reader", RemoteScope::Read).await,
    )
    .await;
    let error = read.publish_change(request).await.unwrap_err();
    assert_ne!(reason(&error), reef_api::error::REMOTE_PUBLISH_DENIED);
    assert!(matches!(
        &error,
        ClientError::Rpc { status, .. } if status.code() == tonic::Code::PermissionDenied
    ));
}

/// #271: through the remote listener, the build environment names no
/// jobserver and no variable: the daemon's machine is not the caller's.
#[tokio::test]
async fn build_environment_is_local_only() {
    let (daemon, addr, fingerprint) = daemon_with(|_| {}).await;
    let secret = token(&daemon, "laptop", RemoteScope::Read).await;
    let remote = connect(addr, &fingerprint, &secret).await;
    let response = remote.get_build_environment("", "").await.unwrap();
    assert!(response.variables.is_empty(), "{response:?}");
    assert!(response.jobserver.is_empty(), "{response:?}");
    assert_eq!(response.nice, 0);
    assert_eq!(
        response.jobserver_skip,
        i32::from(v1::JobserverSkip::Remote)
    );
    // Over the socket, the same daemon offers its jobserver.
    let local = daemon.client.get_build_environment("", "").await.unwrap();
    assert!(!local.jobserver.is_empty(), "{local:?}");
    daemon.stop().await;
}

// ---- paired devices (R3.40) ----

const REDEEM: &str = "/reef.api.v1.RemoteService/RedeemPairing";
const STATUS: &str = "/reef.api.v1.DaemonService/GetDaemonStatus";
const PAIRING_CODE_INVALID: &str = reef_api::error::PAIRING_CODE_INVALID;
/// `[remote] origin` in these tests, which reach it at another port, as a
/// phone behind a port forward does.
const ORIGIN: &str = "https://phone.test:7470";
const AT_ORIGIN: &str = "phone.test:7470";

fn paired_at(config: &mut Config) {
    config.file.remote.names.push("phone.test".to_owned());
    ORIGIN.clone_into(&mut config.file.remote.origin);
}

async fn start_pairing(daemon: &TestDaemon, name: &str) -> String {
    daemon
        .client
        .start_pairing(name, "", None)
        .await
        .unwrap()
        .code
}

/// Redeems `code` at the authority `host`: the token and its secret, or the
/// refusal's reason.
async fn redeem_at(
    addr: SocketAddr,
    host: &str,
    code: &str,
) -> Result<(v1::RemoteToken, String), String> {
    let bearer = format!("Bearer reef_pair_{code}");
    let (parts, body, _) = send(
        addr,
        false,
        request(
            Method::POST,
            host,
            REDEEM,
            &[
                ("content-type", "application/grpc-web+proto"),
                ("origin", &format!("https://{host}")),
                ("authorization", &bearer),
            ],
            frame(&v1::RedeemPairingRequest {}),
        ),
    )
    .await;
    let refused = reason_in(&parts.headers);
    if !refused.is_empty() || parts.status != StatusCode::OK {
        return Err(refused);
    }
    let length = u32::from_be_bytes(body[1..5].try_into().unwrap()) as usize;
    let answer: v1::RedeemPairingResponse = prost::Message::decode(&body[5..5 + length]).unwrap();
    Ok((answer.token.unwrap(), answer.secret))
}

async fn redeem(addr: SocketAddr, code: &str) -> Result<(v1::RemoteToken, String), String> {
    redeem_at(addr, AT_ORIGIN, code).await
}

/// A paired device's bearer string.
async fn device(daemon: &TestDaemon, addr: SocketAddr, name: &str) -> String {
    let code = start_pairing(daemon, name).await;
    redeem(addr, &code).await.unwrap().1
}

/// `path` called at `[remote] origin`: the reason it was refused, or empty.
async fn reason_at_origin(addr: SocketAddr, path: &str, token: &str) -> String {
    reason_in(&call_at(addr, AT_ORIGIN, path, token).await)
}

// R3.40 1: pairing starts on the socket alone, and needs an address to pair at.
#[tokio::test(flavor = "multi_thread")]
async fn pairing_starts_on_the_socket() {
    let (daemon, addr, _) = daemon_with(|config| {
        config.file.remote.names = vec!["mac.example".to_owned(), "10.0.0.1".to_owned()];
    })
    .await;
    let error = daemon
        .client
        .start_pairing("phone", "", None)
        .await
        .unwrap_err();
    assert_eq!(reason(&error), reef_api::error::REMOTE_ORIGIN_REQUIRED);
    let line = format!("origin = \"https://mac.example:{}\"", addr.port());
    let advice = error.advice().unwrap();
    assert!(advice.hint.contains(&line), "{error:?}");
    assert_eq!(advice.next, ["reef", "config", "show"]);
    // Off, as a listener on a port this test may not bind: https's own port
    // is left out, as the configuration asks.
    let off = TestDaemon::start_with(|config| {
        config.file.remote.names = vec!["mac.example".to_owned()];
        "0.0.0.0:443".clone_into(&mut config.file.remote.listen);
    })
    .await;
    let error = off.client.start_pairing("phone", "", None).await;
    let hint = error.unwrap_err().advice().unwrap().hint;
    assert!(hint.contains("origin = \"https://mac.example\""), "{hint}");

    let (daemon, addr, _) = daemon_with(paired_at).await;
    assert_eq!(remote_status(&daemon).await.origin, ORIGIN);
    let start = "/reef.api.v1.RemoteService/StartPairing";
    let write = token(&daemon, "writer", RemoteScope::Write).await;
    for token in [&write, &device(&daemon, addr, "phone").await] {
        assert_eq!(
            reason_at_origin(addr, start, token).await,
            reef_api::error::REMOTE_ACCESS_DENIED
        );
    }
    // The socket holds no code.
    let path = daemon.handle.socket_path().to_owned();
    let channel = tonic::transport::Endpoint::from_static("http://[::]:0")
        .connect_with_connector(tower::service_fn(move |_: http::Uri| {
            let path = path.clone();
            async move {
                let stream = tokio::net::UnixStream::connect(path).await?;
                Ok::<_, std::io::Error>(TokioIo::new(stream))
            }
        }))
        .await
        .unwrap();
    let status = v1::remote_service_client::RemoteServiceClient::new(channel)
        .redeem_pairing(v1::RedeemPairingRequest {})
        .await
        .unwrap_err();
    assert_eq!(
        reef_api::error::detail(&status).unwrap().reason,
        PAIRING_CODE_INVALID
    );
}

// R3.40 1, continued: what a pairing is refused for, before a code is drawn.
#[tokio::test(flavor = "multi_thread")]
async fn a_pairing_names_a_person_a_free_name_and_a_life() {
    let (daemon, addr, _) = daemon_with(paired_at).await;
    token(&daemon, "writer", RemoteScope::Write).await;
    device(&daemon, addr, "phone").await;
    let error = daemon
        .client
        .create_remote_token("made", RemoteScope::Device, None)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("reef remote pair"), "{error:?}");
    for (name, expected) in [
        ("Phone", reef_api::error::INVALID_REMOTE_TOKEN_NAME),
        ("writer", reef_api::error::REMOTE_TOKEN_EXISTS),
    ] {
        let error = daemon
            .client
            .start_pairing(name, "", None)
            .await
            .unwrap_err();
        assert_eq!(reason(&error), expected);
        // Never a rotation, which would end the token and free no name.
        let next = error.advice().unwrap().next;
        assert!(!next.contains(&"rotate".to_owned()), "{next:?}");
    }
    let error = daemon
        .client
        .create_remote_token("phone", RemoteScope::Read, None)
        .await
        .unwrap_err();
    assert_eq!(reason(&error), reef_api::error::REMOTE_TOKEN_EXISTS);
    assert_eq!(
        error.advice().unwrap().next,
        ["reef", "remote", "token", "list"]
    );
    for life in [Duration::from_secs(1), Duration::from_hours(367 * 24)] {
        let error = daemon
            .client
            .start_pairing("other", "", Some(life))
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("1 minute to 366 days"),
            "{error}"
        );
    }
    let error = daemon
        .client
        .start_pairing("other", "nobody", None)
        .await
        .unwrap_err();
    assert_eq!(reason(&error), reef_api::error::IDENTITY_NOT_FOUND);
    daemon
        .client
        .create_identity(v1::CreateIdentityRequest {
            name: "ci".to_owned(),
            kind: v1::IdentityKind::Ci.into(),
            ..v1::CreateIdentityRequest::default()
        })
        .await
        .unwrap();
    let error = daemon
        .client
        .start_pairing("other", "ci", None)
        .await
        .unwrap_err();
    assert_eq!(reason(&error), reef_api::error::SESSION_KEY_REFUSED);
}

// R3.40 2 and 3: a code pairs once, and what a replay, a wrong code and an
// expired one get is one answer; the first device keeps working.
#[tokio::test(flavor = "multi_thread")]
async fn a_code_pairs_once() {
    let (daemon, addr, _) = daemon_with(|config| {
        paired_at(config);
        config.remote_limits.pairing_life = Duration::from_secs(2);
    })
    .await;
    let before = std::time::SystemTime::now();
    let started = daemon
        .client
        .start_pairing("phone", "", None)
        .await
        .unwrap();
    assert_eq!(started.origin, ORIGIN);
    // Typed as it is printed: in two halves, and in any case.
    let typed = format!(
        "{}-{}",
        started.code[..4].to_lowercase(),
        &started.code[4..]
    );
    let (paired, secret) = redeem(addr, &typed).await.unwrap();
    assert_eq!(paired.name, "phone");
    assert_eq!(paired.scope, i32::from(RemoteScope::Device));
    assert_eq!(paired.device_origin, ORIGIN);
    let default = daemon.client.get_identity("").await.unwrap();
    assert_eq!(paired.identity, default.identity.unwrap().name);
    let life = paired.expires_at.unwrap().seconds
        - i64::try_from(
            before
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .unwrap();
    assert!((life - 90 * 86_400).abs() < 60, "{life}");
    let listed = daemon.client.list_remote_tokens_all(false).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, paired.id);
    assert_eq!(listed[0].device_origin, ORIGIN);

    assert_eq!(
        redeem(addr, &started.code).await.unwrap_err(),
        PAIRING_CODE_INVALID
    );
    let other = start_pairing(&daemon, "other").await;
    assert_eq!(
        redeem(addr, "00000000").await.unwrap_err(),
        PAIRING_CODE_INVALID
    );
    tokio::time::sleep(Duration::from_millis(2_100)).await;
    assert_eq!(
        redeem(addr, &other).await.unwrap_err(),
        PAIRING_CODE_INVALID
    );
    assert_eq!(reason_at_origin(addr, STATUS, &secret).await, "");
    assert_eq!(
        daemon
            .client
            .list_remote_tokens_all(true)
            .await
            .unwrap()
            .len(),
        1
    );
}

// R3.40 4: wrong codes put their address in backoff, and enough of them, in
// all, end every code waiting.
#[tokio::test(flavor = "multi_thread")]
async fn wrong_codes_are_counted() {
    let (daemon, addr, _) = daemon_with(|config| {
        paired_at(config);
        config.remote_limits.failures_before_backoff = 3;
        config.remote_limits.backoff = Duration::from_mins(5);
    })
    .await;
    let code = start_pairing(&daemon, "phone").await;
    for _ in 0..3 {
        assert_eq!(
            redeem(addr, "00000000").await.unwrap_err(),
            PAIRING_CODE_INVALID
        );
    }
    // Closed before TLS: the right code is not even read.
    assert!(tls(addr, b"http/1.1").await.is_err());
    drop(code);

    let (daemon, addr, _) = daemon_with(|config| {
        paired_at(config);
        config.remote_limits.failures_before_backoff = 1_000;
        config.remote_limits.pairing_wrong_codes = 5;
    })
    .await;
    let codes = [
        start_pairing(&daemon, "phone").await,
        start_pairing(&daemon, "tablet").await,
    ];
    for _ in 0..5 {
        redeem(addr, "00000000").await.unwrap_err();
    }
    for code in &codes {
        assert_eq!(redeem(addr, code).await.unwrap_err(), PAIRING_CODE_INVALID);
    }
    let tokens = daemon.client.list_remote_tokens_all(true).await.unwrap();
    assert_eq!(tokens.len(), 0);
    // Wrong codes at another address are not guesses at one.
    let code = start_pairing(&daemon, "phone").await;
    for _ in 0..10 {
        let host = format!("localhost:{}", addr.port());
        assert_eq!(
            redeem_at(addr, &host, &code).await.unwrap_err(),
            PAIRING_CODE_INVALID
        );
    }
    redeem(addr, &code).await.unwrap();
}

// Review F1, F16: an address in backoff keeps its live tokens on the
// connections it opened; what is not one is refused there. A code sent to
// another method or address counts against the address too.
#[tokio::test(flavor = "multi_thread")]
async fn backoff_spares_live_tokens() {
    let (daemon, addr, _) = daemon_with(|config| {
        paired_at(config);
        config.remote_limits.failures_before_backoff = 2;
        config.remote_limits.backoff = Duration::from_mins(5);
    })
    .await;
    let phone = device(&daemon, addr, "phone").await;
    let code = start_pairing(&daemon, "tablet").await;
    let io = TokioIo::new(tls(addr, b"h2").await.unwrap());
    let (mut sender, conn) = hyper::client::conn::http2::handshake(TokioExecutor::new(), io)
        .await
        .unwrap();
    tokio::spawn(conn);
    let mut on_connection = async |path: &str, host: &str, bearer: &str| {
        let response = sender
            .send_request(request(
                Method::POST,
                host,
                path,
                &[
                    ("content-type", "application/grpc"),
                    ("te", "trailers"),
                    ("authorization", &format!("Bearer {bearer}")),
                ],
                vec![0, 0, 0, 0, 0],
            ))
            .await
            .unwrap();
        reason_in(response.headers())
    };
    let pairing = format!("reef_pair_{code}");
    assert_eq!(on_connection(STATUS, AT_ORIGIN, &phone).await, "");
    assert_eq!(
        on_connection(STATUS, AT_ORIGIN, &pairing).await,
        reef_api::error::REMOTE_TOKEN_INVALID
    );
    assert_eq!(
        on_connection(REDEEM, "localhost:7470", &pairing).await,
        PAIRING_CODE_INVALID
    );
    // In backoff now: a new connection is closed, and the right code refused.
    assert!(tls(addr, b"http/1.1").await.is_err());
    for bearer in [pairing.as_str(), "reef_0000000000000000_x"] {
        assert_eq!(
            on_connection(REDEEM, AT_ORIGIN, bearer).await,
            reef_api::error::REMOTE_TOKEN_INVALID
        );
    }
    assert_eq!(on_connection(STATUS, AT_ORIGIN, &phone).await, "");
}

// Review F16: a code is for a person who may be revoked before it is typed.
#[tokio::test(flavor = "multi_thread")]
async fn a_revoked_person_is_not_paired() {
    let (daemon, addr, _) = daemon_with(paired_at).await;
    let alice = v1::CreateIdentityRequest {
        name: "alice".to_owned(),
        kind: v1::IdentityKind::Person.into(),
        ..v1::CreateIdentityRequest::default()
    };
    daemon.client.create_identity(alice).await.unwrap();
    let week = Duration::from_hours(7 * 24);
    let start = async || {
        let started = daemon.client.start_pairing("phone", "alice", Some(week));
        started.await.unwrap().code
    };
    let (paired, _) = redeem(addr, &start().await).await.unwrap();
    assert_eq!(paired.identity, "alice");
    let life = paired.expires_at.unwrap().seconds - paired.created_at.unwrap().seconds;
    assert_eq!(life, 7 * 86_400);
    let code = start().await;
    let revoke = v1::RevokeIdentityRequest {
        name: "alice".to_owned(),
        ..v1::RevokeIdentityRequest::default()
    };
    daemon.client.revoke_identity(revoke).await.unwrap();
    assert_eq!(
        redeem(addr, &code).await.unwrap_err(),
        reef_api::error::IDENTITY_REVOKED
    );
    let tokens = daemon.client.list_remote_tokens_all(false).await.unwrap();
    assert_eq!(tokens.len(), 1);
}

// R3.40 5: a pairing code calls one method, and no token calls that one.
#[tokio::test(flavor = "multi_thread")]
async fn a_code_calls_one_method() {
    let (daemon, addr, _) = daemon_with(|config| {
        paired_at(config);
        config.remote_limits.failures_before_backoff = 100_000;
    })
    .await;
    let code = start_pairing(&daemon, "phone").await;
    let bearer = format!("reef_pair_{code}");
    let mut methods: Vec<&str> = reef_api::methods().filter(|path| *path != REDEEM).collect();
    methods.push("/reef.daemon.v0.Daemon/Status");
    methods.push("/reef.api.v1.RemoteService/Nope");
    for path in methods {
        assert_eq!(
            reason_at_origin(addr, path, &bearer).await,
            reef_api::error::REMOTE_TOKEN_INVALID,
            "{path}"
        );
    }
    // None of them used the code up, or was a guess at it.
    redeem(addr, &code).await.unwrap();
    for scope in [RemoteScope::Read, RemoteScope::Write] {
        let token = token(&daemon, &format!("t{}", scope as i32), scope).await;
        assert_eq!(
            reason_at_origin(addr, REDEEM, &token).await,
            reef_api::error::REMOTE_ACCESS_DENIED
        );
    }
    let phone = device(&daemon, addr, "phone").await;
    assert_eq!(
        reason_at_origin(addr, REDEEM, &phone).await,
        reef_api::error::REMOTE_ACCESS_DENIED
    );
}

// R3.40 6: of two redeems of one code at once, one makes a token.
#[tokio::test(flavor = "multi_thread")]
async fn racing_redeems_make_one_device() {
    let (daemon, addr, _) = daemon_with(paired_at).await;
    for round in 0..4 {
        let code = start_pairing(&daemon, &format!("phone{round}")).await;
        let (a, b, c) = tokio::join!(
            redeem(addr, &code),
            redeem(addr, &code),
            redeem(addr, &code)
        );
        assert_eq!([&a, &b, &c].iter().filter(|r| r.is_ok()).count(), 1);
        assert_eq!(
            daemon
                .client
                .list_remote_tokens_all(true)
                .await
                .unwrap()
                .len(),
            round + 1
        );
    }
}

/// The writes a paired device makes with its token alone, or carrying its
/// own touch (R3.40 pull request 2).
const DEVICE_WRITES: [&str; 11] = [
    "/reef.api.v1.InboxService/MarkInboxSeen",
    "/reef.api.v1.IdentityService/StartPasskeyRegistration",
    "/reef.api.v1.IdentityService/RegisterPasskey",
    "/reef.api.v1.IdentityService/RemovePasskey",
    "/reef.api.v1.IdentityService/RequestApproval",
    "/reef.api.v1.IdentityService/ResolveApproval",
    "/reef.api.v1.EvidenceService/AddEvidence",
    "/reef.api.v1.IdentityService/StartDeviceVerification",
    "/reef.api.v1.IdentityService/VerifyDevice",
    "/reef.api.v1.PushService/SubscribePush",
    "/reef.api.v1.PushService/UnsubscribePush",
];

/// The writes a paired device makes once verified (R3.40 pull request 2).
const VERIFIED_WRITES: [&str; 4] = [
    "/reef.api.v1.ChangeService/TransitionChange",
    "/reef.api.v1.CommentService/CreateComment",
    "/reef.api.v1.CommentService/UpdateInstruction",
    "/reef.api.v1.LandingService/LandChange",
];

// R3.40 8 and 28: a device calls every READ method and the writes of its
// table; a write that needs a verification says so, and every other write and
// every ADMIN method is refused at the gate, naming the device's scope.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_reads() {
    use reef_api::v1::Access;
    let (daemon, addr, _) = daemon_with(|config| {
        paired_at(config);
        config.remote_limits.max_requests_per_token = 1_000;
        config.remote_limits.max_streams_per_token = 1_000;
    })
    .await;
    let phone = device(&daemon, addr, "phone").await;
    let mut methods: Vec<&str> = reef_api::methods().collect();
    methods.push("/reef.daemon.v0.Daemon/Status");
    for path in methods {
        let headers = call_at(addr, AT_ORIGIN, path, &phone).await;
        let reason = reason_in(&headers);
        let want = if reef_api::access(path) == Some(Access::Read) || DEVICE_WRITES.contains(&path)
        {
            None
        } else if VERIFIED_WRITES.contains(&path) {
            Some(reef_api::error::DEVICE_VERIFICATION_REQUIRED)
        } else {
            Some(reef_api::error::REMOTE_ACCESS_DENIED)
        };
        match want {
            None => assert!(
                reason != reef_api::error::REMOTE_ACCESS_DENIED
                    && reason != reef_api::error::DEVICE_VERIFICATION_REQUIRED,
                "{path}: {headers:?}"
            ),
            Some(want) => assert_eq!(reason, want, "{path}: {headers:?}"),
        }
        if reason == reef_api::error::REMOTE_ACCESS_DENIED {
            let status = tonic::Status::from_header_map(&headers).unwrap();
            let detail = reef_api::error::detail(&status).unwrap();
            assert_eq!(detail.metadata["scope"], "device", "{path}");
        }
    }
    assert_eq!(
        reason_at_origin(addr, "/reef.api.v1.InboxService/MarkInboxSeen", &phone).await,
        ""
    );
}

// R3.40 9: a device works at the one address it was paired at.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_works_at_its_origin() {
    let (daemon, addr, _) = daemon_with(|config| {
        paired_at(config);
        config.file.remote.names.push("other.test".to_owned());
    })
    .await;
    let phone = device(&daemon, addr, "phone").await;
    assert_eq!(reason_at_origin(addr, STATUS, &phone).await, "");
    for host in [
        "other.test:7470",
        "phone.test",
        "phone.test:443",
        "phone.test:7471",
        "PHONE.test:7470",
        "phone.test.:7470",
        "127.0.0.1:7470",
        "[::1]:7470",
    ] {
        for path in [STATUS, "/reef.api.v1.InboxService/MarkInboxSeen"] {
            let headers = call_at(addr, host, path, &phone).await;
            assert_eq!(
                reason_in(&headers),
                reef_api::error::REMOTE_ORIGIN_CHANGED,
                "{host} {path}"
            );
        }
    }
    // A code is refused elsewhere too, and not used up there.
    let code = start_pairing(&daemon, "tablet").await;
    for host in ["other.test:7470", "127.0.0.1:7470"] {
        assert_eq!(
            redeem_at(addr, host, &code).await.unwrap_err(),
            PAIRING_CODE_INVALID
        );
    }
    redeem(addr, &code).await.unwrap();
    // Not a device's token.
    let read = token(&daemon, "reader", RemoteScope::Read).await;
    assert_eq!(
        reason_in(&call_at(addr, "other.test:7470", STATUS, &read).await),
        ""
    );

    let mut stopped = daemon.stop_keeping().await;
    "https://other.test:7470".clone_into(&mut stopped.config.file.remote.origin);
    let moved = stopped.start().await;
    let addr = listening(&moved).await;
    let headers = call_at(addr, AT_ORIGIN, STATUS, &phone).await;
    assert_eq!(reason_in(&headers), reef_api::error::REMOTE_ORIGIN_CHANGED);
    let status = tonic::Status::from_header_map(&headers).unwrap();
    let detail = reef_api::error::detail(&status).unwrap();
    assert_eq!(detail.metadata["device_origin"], ORIGIN);
    assert_eq!(detail.metadata["origin"], "https://other.test:7470");
    assert_eq!(
        reason_in(&call_at(addr, "other.test:7470", STATUS, &phone).await),
        reef_api::error::REMOTE_ORIGIN_CHANGED
    );
}

// R3.40 10: pairing again under one name ends the old token at the redeem,
// and a device's token is not rotated.
#[tokio::test(flavor = "multi_thread")]
async fn pairing_again_replaces_the_device() {
    let (daemon, addr, _) = daemon_with(|config| {
        paired_at(config);
        config.remote_limits.max_tokens = 1;
    })
    .await;
    let first = device(&daemon, addr, "phone").await;
    let code = start_pairing(&daemon, "phone").await;
    assert_eq!(reason_at_origin(addr, STATUS, &first).await, "");
    // At the limit of live tokens, the one it replaces makes room for it.
    let (_, second) = redeem(addr, &code).await.unwrap();
    assert_eq!(reason_at_origin(addr, STATUS, &second).await, "");
    let headers = call_at(addr, AT_ORIGIN, STATUS, &first).await;
    let status = tonic::Status::from_header_map(&headers).unwrap();
    let detail = reef_api::error::detail(&status).unwrap();
    assert_eq!(detail.reason, reef_api::error::REMOTE_TOKEN_INVALID);
    assert_eq!(detail.metadata["state"], "revoked");
    let error = daemon
        .client
        .rotate_remote_token("phone", Duration::ZERO)
        .await
        .unwrap_err();
    assert_eq!(reason(&error), reef_api::error::DEVICE_TOKEN_ROTATE);
    assert_eq!(reason_at_origin(addr, STATUS, &second).await, "");

    // And after a restart, the one it replaced is still ended.
    let daemon = daemon.restart().await;
    let addr = listening(&daemon).await;
    assert_eq!(reason_at_origin(addr, STATUS, &second).await, "");
    assert_eq!(
        reason_at_origin(addr, STATUS, &first).await,
        reef_api::error::REMOTE_TOKEN_INVALID
    );

    // A full daemon draws no code that could make no token.
    let error = daemon
        .client
        .start_pairing("tablet", "", None)
        .await
        .unwrap_err();
    assert_eq!(reason(&error), reef_api::error::TOO_MANY_REMOTE_TOKENS);

    // A token that took the name since the start is never replaced.
    let code = start_pairing(&daemon, "phone").await;
    daemon.client.revoke_remote_token("phone").await.unwrap();
    let laptop = token(&daemon, "phone", RemoteScope::Write).await;
    assert_eq!(
        redeem(addr, &code).await.unwrap_err(),
        reef_api::error::REMOTE_TOKEN_EXISTS
    );
    assert_eq!(reason_at_origin(addr, STATUS, &laptop).await, "");
}

// R3.40 11: a revoke ends a device's streams within a second.
#[tokio::test(flavor = "multi_thread")]
async fn revoking_a_device_ends_its_streams() {
    let (daemon, addr, _) = daemon_with(paired_at).await;
    let phone = device(&daemon, addr, "phone").await;
    let bearer = format!("Bearer {phone}");
    let response = open(
        addr,
        true,
        request(
            Method::POST,
            AT_ORIGIN,
            "/reef.api.v1.InboxService/WatchInbox",
            &[
                ("content-type", "application/grpc"),
                ("te", "trailers"),
                ("authorization", &bearer),
            ],
            vec![0, 0, 0, 0, 0],
        ),
    )
    .await;
    let mut body = response.into_body();
    body.frame().await.unwrap().unwrap();
    let revoked = Instant::now();
    daemon.client.revoke_remote_token("phone").await.unwrap();
    let trailers = tokio::time::timeout(3 * SECOND, async {
        loop {
            let frame = body.frame().await.unwrap().unwrap();
            if let Ok(trailers) = frame.into_trailers() {
                return trailers;
            }
        }
    })
    .await
    .expect("the revoked stream never ended");
    assert!(revoked.elapsed() < SECOND, "{:?}", revoked.elapsed());
    assert_eq!(reason_in(&trailers), reef_api::error::REMOTE_TOKEN_INVALID);
}

// R3.40 13: what an app is installed from is served here, and no response
// lets a page register a service worker.
#[tokio::test(flavor = "multi_thread")]
async fn the_app_installs_from_the_remote_listener() {
    let (_daemon, addr, _) = daemon_with(paired_at).await;
    let get = async |path: &str| {
        send(
            addr,
            false,
            request(Method::GET, AT_ORIGIN, path, &[], Vec::new()),
        )
        .await
    };
    let (index, _, _) = get("/").await;
    let csp = index.headers["content-security-policy"].to_str().unwrap();
    assert!(csp.contains("worker-src 'self'"), "{csp}");
    assert!(csp.contains("manifest-src 'self'"), "{csp}");
    for (path, content_type) in [
        ("app.webmanifest", "application/manifest+json"),
        ("apple-touch-icon.png", "image/png"),
        ("icon-192.png", "image/png"),
        ("icon-512.png", "image/png"),
    ] {
        let (parts, body, _) = get(&format!("/{path}")).await;
        if reef_web::BUILT {
            assert_eq!(parts.status, StatusCode::OK, "{path}");
            assert_eq!(parts.headers["content-type"], content_type);
            assert_eq!(body.as_ref(), reef_web::get(path).unwrap().bytes);
        } else {
            assert_eq!(parts.status, StatusCode::NOT_FOUND, "{path}");
        }
    }
    // The app's worker is served at its fixed path (R3.40), and no other
    // path serves it in the app's place.
    let (parts, body, _) = get("/sw.js").await;
    if reef_web::BUILT {
        assert_eq!(parts.status, StatusCode::OK);
        assert_eq!(
            parts.headers["content-type"],
            "text/javascript; charset=utf-8"
        );
        assert_eq!(body.as_ref(), reef_web::get("sw.js").unwrap().bytes);
    } else {
        assert_eq!(parts.status, StatusCode::NOT_FOUND);
    }
}

const SUBSCRIBE: &str = "/reef.api.v1.PushService/SubscribePush";

// R3.40 44: a read token, a write token, the socket and the local web are
// refused a subscription; a device's revoked token is refused and its row
// goes with the token.
#[tokio::test(flavor = "multi_thread")]
async fn only_a_device_subscribes() {
    let (daemon, addr, _) = daemon_with(|config| {
        paired_at(config);
        config.remote_limits.max_requests_per_token = 1_000;
    })
    .await;
    for (scope, want) in [
        (RemoteScope::Read, reef_api::error::REMOTE_ACCESS_DENIED),
        (RemoteScope::Write, reef_api::error::DEVICE_REQUIRED),
    ] {
        let token = token(&daemon, &format!("t{}", scope as i32), scope).await;
        assert_eq!(
            reason_at_origin(addr, SUBSCRIBE, &token).await,
            want,
            "{scope:?}"
        );
    }
    // A device's call passes the gate and reaches the handler, which says
    // what is wrong with an empty subscription rather than refusing it.
    let code = start_pairing(&daemon, "phone").await;
    let (row, secret) = redeem(addr, &code).await.unwrap();
    let state = daemon.handle.state();
    let random = ring::rand::SystemRandom::new();
    let private =
        ring::agreement::EphemeralPrivateKey::generate(&ring::agreement::ECDH_P256, &random)
            .unwrap();
    let p256dh = private.compute_public_key().unwrap().as_ref().to_vec();
    reef_daemon::testing::push::subscribe(
        state,
        &row.id,
        "https://fcm.googleapis.com/wp/one",
        p256dh,
        vec![7; 16],
    )
    .unwrap();
    assert!(state.db.push_subscription(&row.id).unwrap().is_some());
    daemon.client.revoke_remote_token("phone").await.unwrap();
    assert!(
        state.db.push_subscription(&row.id).unwrap().is_none(),
        "a revoke deletes the subscription"
    );
    assert_eq!(
        reason_at_origin(addr, SUBSCRIBE, &secret).await,
        reef_api::error::REMOTE_TOKEN_INVALID
    );
}
