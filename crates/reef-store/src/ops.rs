//! The ops port: liveness, readiness and metrics over HTTP/1.1, outside the
//! API's listener and its auth layer (ADR 0129 decision 14). It serves no
//! repository data.
//!
//! What readiness asks about is looked at on timers, so a request costs the
//! database and the bucket nothing.

use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use http_body_util::{BodyExt as _, Empty, Full};
use hyper::body::{Bytes, Incoming};
use hyper::{Method, Request, Response, StatusCode, header};
use hyper_util::rt::TokioIo;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{MissedTickBehavior, interval, sleep, timeout};
use tokio_rustls::{TlsAcceptor, TlsConnector};

use crate::auth::Tokens;
use crate::bucket::Key;
use crate::config::Config;
use crate::db::{Session, migrate};
use crate::limits::{Admission, Slots};
use crate::listener::{ACCEPT_BACKOFF, only_its_own};
use crate::metrics::{Metrics, Now};
use crate::store::Replica;
use crate::subscribe::feed::Notices;

/// The most connections the port holds, and one address of them: so that one
/// address cannot keep a probe or a scrape out.
const CONNECTIONS: usize = 64;
const PER_ADDRESS: usize = 8;
/// The longest one connection lasts, its handshake included.
const CONNECTION_LIMIT: Duration = Duration::from_secs(10);

/// Between two looks at the database, and how old the last good one may be.
const DATABASE_EVERY: Duration = Duration::from_millis(500);
const DATABASE_GOOD_FOR: Duration = Duration::from_secs(2);
/// The same for the bucket.
const BUCKET_EVERY: Duration = Duration::from_secs(5);
const BUCKET_GOOD_FOR: Duration = Duration::from_secs(10);
const DATABASE_LIMIT: Duration = Duration::from_millis(1500);
const BUCKET_LIMIT: Duration = Duration::from_secs(4);

/// What the looks at the database and the bucket found.
#[derive(Default)]
pub(crate) struct Health {
    database_at: Mutex<Option<Duration>>,
    bucket_at: Mutex<Option<Duration>>,
    migrated: AtomicBool,
    blocked: AtomicI64,
    /// Set as the server is told to stop.
    pub(crate) stopping: AtomicBool,
}

fn seen(at: &Mutex<Option<Duration>>, when: Duration) {
    *at.lock().unwrap_or_else(PoisonError::into_inner) = Some(when);
}

fn fresh(at: &Mutex<Option<Duration>>, now: Duration, limit: Duration) -> bool {
    at.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .is_some_and(|at| now.saturating_sub(at) <= limit)
}

/// Asks the database, on a session of its own: a full pool does not make a
/// replica unready, which would hand its clients to the next one.
pub(crate) async fn watch_database(replica: Arc<Replica>, health: Arc<Health>) {
    let mut ticks = interval(DATABASE_EVERY);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut session: Option<Session> = None;
    loop {
        ticks.tick().await;
        let began = replica.clock.boot_now();
        let look = async {
            let open = match session.take() {
                Some(open) => open,
                None => replica.database.session("").await?,
            };
            let migrated = migrate::all_applied(&*open).await?;
            let blocked = open
                .query_one(
                    "SELECT count(*) FROM repositories WHERE blocked_at IS NOT NULL",
                    &[],
                )
                .await?;
            Ok::<_, crate::db::DbError>((open, migrated, blocked.get::<_, i64>(0)))
        };
        // A session that did not answer is dropped with the look, which
        // closes it.
        if let Ok(Ok((open, migrated, blocked))) = timeout(DATABASE_LIMIT, look).await {
            session = Some(open);
            health.migrated.store(migrated, Ordering::Relaxed);
            health.blocked.store(blocked, Ordering::Relaxed);
            seen(&health.database_at, began);
        }
    }
}

/// Asks the bucket for the ownership record's size.
pub(crate) async fn watch_bucket(replica: Arc<Replica>, record: Key, health: Arc<Health>) {
    let mut ticks = interval(BUCKET_EVERY);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        let began = replica.clock.boot_now();
        if let Ok(Ok(Some(_))) = timeout(BUCKET_LIMIT, replica.bucket.head(&record)).await {
            seen(&health.bucket_at, began);
        }
    }
}

/// What the port answers from.
pub(crate) struct Ops {
    pub(crate) replica: Arc<Replica>,
    pub(crate) health: Arc<Health>,
    pub(crate) notices: Arc<Notices>,
    /// The tokens calls are judged by, and how old they may be; `None` where
    /// the server was given an authenticator of its own.
    pub(crate) tokens: Option<(Arc<Tokens>, Duration)>,
    pub(crate) admission: Arc<Admission>,
    pub(crate) metrics: Arc<Metrics>,
}

impl Ops {
    /// Whether the replica is ready, and every check by name.
    fn ready(&self) -> (bool, serde_json::Value) {
        let now = self.replica.clock.boot_now();
        let health = &self.health;
        let checks = [
            ("serving", !health.stopping.load(Ordering::Relaxed)),
            ("migrations", health.migrated.load(Ordering::Relaxed)),
            (
                "database",
                fresh(&health.database_at, now, DATABASE_GOOD_FOR),
            ),
            ("bucket", fresh(&health.bucket_at, now, BUCKET_GOOD_FOR)),
            ("signing_key", self.notices.key_usable()),
            ("feed", self.notices.listening()),
            (
                "tokens",
                self.tokens
                    .as_ref()
                    .is_none_or(|(tokens, limit)| !tokens.older_than(now, *limit)),
            ),
        ];
        let ready = checks.iter().all(|(_, passed)| *passed);
        let checks: serde_json::Map<String, serde_json::Value> = checks
            .iter()
            .map(|(name, passed)| ((*name).to_owned(), (*passed).into()))
            .collect();
        let body = serde_json::json!({
            "ready": ready,
            "checks": checks,
            // Neither stops a replica from serving what it can.
            "owner_valid": self.replica.owner.held().is_some(),
            "blocked_repositories": health.blocked.load(Ordering::Relaxed),
        });
        (ready, body)
    }

    fn metrics(&self) -> Result<String, std::fmt::Error> {
        let pool = self.replica.pool.counts();
        self.metrics.text(&Now {
            connections: self.admission.connections(),
            backoff_addresses: self.admission.backed_off(),
            owner_valid: self.replica.owner.held().is_some(),
            blocked_repositories: self.health.blocked.load(Ordering::Relaxed),
            pool_in_use: pool.in_use,
            pool_idle: pool.idle,
            pool_waiting: pool.waiting + self.replica.writes.waiting(),
        })
    }

    fn answer(&self, request: &Request<Incoming>) -> Response<Full<Bytes>> {
        let (status, kind, body) = match (request.method(), request.uri().path()) {
            (&Method::GET, "/healthz") => (StatusCode::OK, "text/plain", "ok\n".to_owned()),
            (&Method::GET, "/readyz") => {
                let (ready, body) = self.ready();
                let status = if ready {
                    StatusCode::OK
                } else {
                    StatusCode::SERVICE_UNAVAILABLE
                };
                (status, "application/json", format!("{body}\n"))
            }
            (&Method::GET, "/metrics") => match self.metrics() {
                Ok(text) => (
                    StatusCode::OK,
                    "application/openmetrics-text; version=1.0.0; charset=utf-8",
                    text,
                ),
                Err(error) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "text/plain",
                    format!("{error}\n"),
                ),
            },
            _ => (
                StatusCode::NOT_FOUND,
                "text/plain",
                "not found\n".to_owned(),
            ),
        };
        let mut response = Response::new(Full::new(Bytes::from(body)));
        *response.status_mut() = status;
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, header::HeaderValue::from_static(kind));
        response
    }

    async fn connection(&self, stream: impl AsyncRead + AsyncWrite + Unpin) {
        let service = hyper::service::service_fn(|request| {
            let answer = self.answer(&request);
            async move { Ok::<_, Infallible>(answer) }
        });
        let served = hyper::server::conn::http1::Builder::new()
            .keep_alive(false)
            .serve_connection(TokioIo::new(stream), service)
            .await;
        if let Err(error) = served {
            tracing::debug!(error = %error, "an ops connection failed");
        }
    }
}

/// Serves the port, over TLS where `tls` is given, until the server's loops
/// are ended: readiness answers 503 for as long as a stopping server drains.
pub(crate) async fn serve(listener: TcpListener, ops: Arc<Ops>, tls: Option<TlsAcceptor>) {
    let held = Slots::new(CONNECTIONS);
    let by_address = Slots::new(PER_ADDRESS);
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                if !only_its_own(&error) {
                    sleep(ACCEPT_BACKOFF).await;
                }
                continue;
            }
        };
        let address = crate::limits::address_of(peer.ip()).to_string();
        let (Some(all), Some(own)) = (held.take(""), by_address.take(&address)) else {
            continue;
        };
        let (ops, tls) = (ops.clone(), tls.clone());
        tokio::spawn(async move {
            let _held = (all, own);
            let served = async {
                match tls {
                    None => ops.connection(stream).await,
                    Some(acceptor) => {
                        if let Ok(stream) = acceptor.accept(stream).await {
                            ops.connection(stream).await;
                        }
                    }
                }
            };
            let _ = timeout(CONNECTION_LIMIT, served).await;
        });
    }
}

/// The loopback form of the address the port listens on.
fn here(address: SocketAddr) -> SocketAddr {
    match address.ip() {
        IpAddr::V4(four) if four.is_unspecified() => {
            SocketAddr::from((Ipv4Addr::LOCALHOST, address.port()))
        }
        IpAddr::V6(six) if six.is_unspecified() => {
            SocketAddr::from((Ipv6Addr::LOCALHOST, address.port()))
        }
        _ => address,
    }
}

/// Accepts whatever certificate the local process presents: the probe asks
/// this machine's own server, under a name no certificate has to hold.
#[derive(Debug)]
struct OwnProcess(Arc<CryptoProvider>);

impl ServerCertVerifier for OwnProcess {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            signed,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            signed,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// What `/readyz` answers: whether the server is ready, and its body.
async fn get_ready(
    stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
) -> Result<(bool, String), Box<dyn std::error::Error + Send + Sync>> {
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
    tokio::spawn(connection);
    let request = Request::get("/readyz")
        .header(header::HOST, "localhost")
        .body(Empty::<Bytes>::new())?;
    let response = sender.send_request(request).await?;
    let ready = response.status() == StatusCode::OK;
    let body = response.into_body().collect().await?.to_bytes();
    Ok((ready, String::from_utf8_lossy(&body).into_owned()))
}

/// Asks the server that runs on this machine under `config` whether it is
/// ready, as `reef-store health` does.
pub async fn health(config: &Config) -> std::io::Result<(bool, String)> {
    let address = here(config.ops.address);
    let unreachable =
        |why: String| std::io::Error::other(format!("cannot ask the ops port at {address}: {why}"));
    let asked = async {
        let stream = TcpStream::connect(address).await?;
        if !config.ops.tls {
            return get_ready(stream).await;
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls = ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(OwnProcess(provider)))
            .with_no_client_auth();
        let name = ServerName::IpAddress(address.ip().into());
        get_ready(
            TlsConnector::from(Arc::new(tls))
                .connect(name, stream)
                .await?,
        )
        .await
    };
    timeout(CONNECTION_LIMIT, asked)
        .await
        .map_err(|_| unreachable("no answer in time".to_owned()))?
        .map_err(|error| unreachable(error.to_string()))
}
