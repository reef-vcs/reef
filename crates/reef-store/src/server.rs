//! [`Server`]: a replica and its listener.

use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use prometheus_client::metrics::counter::Counter;
use prometheus_client::registry::Registry;
use reef_api::store::auth::{Authenticator, Authorizer, ScopeAuthorizer};
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, mpsc};
use tokio::task::AbortHandle;
use tokio::time::{MissedTickBehavior, interval, sleep, timeout};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_util::sync::CancellationToken;
use tonic::codegen::tokio_stream::wrappers::ReceiverStream;

use crate::auth::{TOKEN_POLL, TOKENS_GOOD_FOR, TokenAuthenticator, Tokens};
use crate::bucket::{Bucket, S3Bucket};
use crate::clock::{Clock, SystemClock};
use crate::config::{Config, DatabaseTls, ShutdownConfig};
use crate::db;
use crate::limits::{Admission, Slots};
use crate::listener::{self, HANDSHAKE_TIMEOUT, Intake, MAX_HANDSHAKES, PROXY_HEADER_TIMEOUT};
use crate::metrics::{Measure, Metrics};
use crate::ops::{self, Health, Ops};
use crate::service::{self, Age, Bounds, DEADLINE, Guard, Recent, Served};
use crate::store::{Knobs, LoopEnded, Replica, StartError, Store, system_time};
use crate::streams::{self, Judge, Streams};
use crate::subscribe::feed::{self, Notices, Reload};
use crate::tls::{self, Certificate};

/// What a server is given besides its configuration.
pub struct Seams {
    /// The time the store writes and judges by.
    pub clock: Arc<dyn Clock>,
    /// Who a bearer is; `None` for the tokens of the `tokens` table.
    pub authenticator: Option<Arc<dyn Authenticator>>,
    /// What a caller may do.
    pub authorizer: Arc<dyn Authorizer>,
    /// The bucket; `None` for the S3 bucket the configuration names.
    pub bucket: Option<Arc<dyn Bucket>>,
    pub(crate) timings: Timings,
}

impl Default for Seams {
    fn default() -> Self {
        Self {
            clock: Arc::new(SystemClock),
            authenticator: None,
            authorizer: Arc::new(ScopeAuthorizer),
            bucket: None,
            timings: Timings::default(),
        }
    }
}

/// The intervals and limits a test shortens.
#[derive(Clone, Debug)]
#[cfg_attr(not(feature = "testing"), allow(unreachable_pub))]
pub struct Timings {
    /// The replica's loops.
    pub replica: Knobs,
    /// The longest a TLS handshake may take.
    pub handshake: Duration,
    /// The longest a call may take.
    pub deadline: Duration,
    /// Between two reads of the tokens.
    pub token_poll: Duration,
    /// How old the last good read of the tokens may be for a call to be
    /// accepted.
    pub token_age_limit: Duration,
    /// Between two looks at the signing key, and at the notice connection.
    pub key_poll: Duration,
    /// Between two looks at the certificate.
    pub certificate_check: Duration,
    /// What `listen.address` resolves to, in place of the lookup.
    pub resolved: Option<Vec<SocketAddr>>,
    /// The longest a trusted proxy's header may take.
    pub proxy_header: Duration,
    /// The most calls one token has in flight.
    pub calls_per_token: usize,
    /// The most write calls one repository has in flight.
    pub writes_per_repository: usize,
    /// How long a fetch stream's reader may leave a frame.
    pub stream_stall: Duration,
    /// How long a stream's ending may wait to be taken before its connection
    /// is closed.
    pub stream_grace: Duration,
    /// What the fetch streams may hold between them.
    pub stream_memory: usize,
    /// The most tree entries one fetch's walk looks at.
    pub stream_walk_work: u64,
    /// How many fetch plans walk their trees at once.
    pub stream_walk_places: usize,
    /// How long a wide fetch plan waits for its place.
    pub stream_wide_wait: Duration,
    /// What one round of a plan reads before the plan counts as wide.
    pub stream_wide_round: u64,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            replica: Knobs::default(),
            handshake: HANDSHAKE_TIMEOUT,
            deadline: DEADLINE,
            token_poll: TOKEN_POLL,
            token_age_limit: TOKENS_GOOD_FOR,
            key_poll: Duration::from_secs(5),
            certificate_check: Duration::from_secs(60),
            resolved: None,
            proxy_header: PROXY_HEADER_TIMEOUT,
            calls_per_token: 32,
            writes_per_repository: 32,
            stream_stall: streams::STALL,
            stream_grace: streams::GRACE,
            stream_memory: streams::MEMORY,
            stream_walk_work: streams::WALK_WORK,
            stream_walk_places: streams::walk_places(),
            stream_wide_wait: streams::WIDE_WAIT,
            stream_wide_round: streams::WIDE_ROUND,
        }
    }
}

/// Between two looks for connections that show no live token.
const SWEEP_EVERY: Duration = Duration::from_secs(1);

/// How long an ended call's answer has to leave before its connection is cut.
const ANSWERING: Duration = Duration::from_millis(500);

/// The store server.
pub struct Server;

impl Server {
    /// Starts a replica over an initialized store and serves it on
    /// `listen.address`, and its health and metrics on `ops.address`.
    #[allow(
        clippy::too_many_lines,
        reason = "one replica's parts, wired in the order they have to exist"
    )]
    pub async fn start(config: &Config, seams: Seams) -> Result<ServerHandle, StartError> {
        config.validate()?;
        let Seams {
            clock,
            authenticator,
            authorizer,
            bucket,
            timings,
        } = seams;
        // Before anything is opened.
        let resolved = timings.resolved.clone();
        let addresses = listener::resolve(&config.listen.address, resolved).await?;
        let caps = listener::caps(&config.listen, config.database.max_connections)?;
        warn_of_plaintext(config);
        let bucket = match bucket {
            Some(bucket) => bucket,
            None => Arc::new(S3Bucket::new(&config.bucket)?),
        };
        let mut registry = Registry::default();
        let mut store = Store::start(
            config,
            bucket,
            clock.clone(),
            authorizer.clone(),
            timings.replica,
            &mut registry,
        )
        .await?;
        let metrics = Metrics::register(registry, &store.replica.metrics);
        let replica = store.replica.clone();
        let now = system_time(clock.now_ms());
        let certificate = Arc::new(Certificate::load(&config.tls, &replica, now).await?);
        let tls = tls::server_config(certificate.clone())?;
        let tokens = read_tokens(&replica, &*clock).await?;
        // Only the store's own tokens are judged by what was last read.
        let own = authenticator.is_none().then(|| tokens.clone());
        let age = own.clone().map(|tokens| {
            Arc::new(Age {
                tokens,
                clock: clock.clone(),
                limit: timings.token_age_limit,
            })
        });
        let recent = Recent(age.clone());
        let authenticator = authenticator
            .unwrap_or_else(|| Arc::new(TokenAuthenticator::new(tokens.clone(), clock.clone())));

        let refused = |at: String, source| StartError::Bind {
            address: format!("{} ({at})", config.listen.address),
            source,
        };
        let listeners = listener::bind(&addresses)
            .await
            .map_err(|(at, source)| refused(at.to_string(), source))?;
        // `resolve` answers at least one address.
        let address = listeners[0]
            .local_addr()
            .map_err(|source| refused("bound".to_owned(), source))?;
        let ops_port = OpsPort::bind(config, &tls).await?;
        let ops_address = ops_port.address;

        let closing = CancellationToken::new();
        let calls = CancellationToken::new();
        let cut = CancellationToken::new();
        let (connections, incoming) = mpsc::channel(MAX_HANDSHAKES);
        let notices = Arc::new(Notices::default());
        keep_current(
            &mut store,
            certificate.clone(),
            tokens,
            clock.clone(),
            &timings,
            (notices.clone(), metrics.feed_connections.clone()),
        );
        let admission = Admission::new(clock.clone(), caps);
        store.run_loop(sweep(admission.clone(), own.clone(), clock.clone()));
        let replica = store.replica.clone();
        let health = serve_ops(
            &mut store,
            ops_port,
            Ops {
                replica,
                health: Arc::new(Health::default()),
                notices,
                tokens: own.map(|tokens| (tokens, timings.token_age_limit)),
                admission: admission.clone(),
                metrics: metrics.clone(),
            },
        );
        let trusted: Vec<IpAddr> = config
            .listen
            .trusted_proxies
            .iter()
            .map(IpAddr::to_canonical)
            .collect();
        accept_on(
            &mut store,
            listeners,
            &Intake {
                acceptor: TlsAcceptor::from(Arc::new(tls)),
                handshakes: Arc::new(Semaphore::new(MAX_HANDSHAKES)),
                handshake_timeout: timings.handshake,
                proxy_header_timeout: timings.proxy_header,
                trusted_proxies: trusted.into(),
                admission,
                metrics: metrics.clone(),
                closing: closing.clone(),
                cut: cut.clone(),
                connections,
            },
        );

        let store = Arc::new(store);
        let bounds = Bounds {
            deadline: timings.deadline,
            ended: calls.clone(),
        };
        let guard = Guard {
            authenticator: authenticator.clone(),
            calls: Slots::new(timings.calls_per_token),
            metrics: metrics.clone(),
        };
        let streams = Streams::new(
            Judge {
                age,
                authorizer: authorizer.clone(),
                ended: calls.clone(),
            },
            store.replica.metrics.clone(),
            streams::Bounds {
                memory: timings.stream_memory,
                stall: timings.stream_stall,
                grace: timings.stream_grace,
                walk_work: timings.stream_walk_work,
                walk_places: timings.stream_walk_places,
                wide_wait: timings.stream_wide_wait,
                wide_round: timings.stream_wide_round,
                reads: config.database.max_connections / 2,
            },
        );
        let streams = Arc::new(streams);
        #[cfg(feature = "testing")]
        let walks = streams.walks.clone();
        let served_by = Served {
            streams,
            store: store.clone(),
            writes: Slots::new(timings.writes_per_repository),
            metrics: metrics.clone(),
        };
        let router = service::router(
            Measure(metrics),
            recent,
            guard,
            (authenticator, authorizer),
            bounds,
            served_by,
        );
        let served = CancellationToken::new();
        let task = tokio::spawn({
            let done = served.clone().drop_guard();
            let closed = closing.clone().cancelled_owned();
            async move {
                let _done = done;
                if let Err(error) = router
                    .serve_with_incoming_shutdown(ReceiverStream::new(incoming), closed)
                    .await
                {
                    tracing::error!(error = %error, "the listener failed");
                }
            }
        });
        tracing::info!(address = %address, pin = %certificate.pin(), "serving");
        tracing::info!(address = %ops_address, "serving health and metrics");
        Ok(ServerHandle {
            store,
            health,
            address,
            ops_address,
            certificate,
            closing,
            calls,
            cut,
            served,
            task: task.abort_handle(),
            limits: config.shutdown,
            #[cfg(feature = "testing")]
            walks,
        })
    }
}

/// The tokens as the database holds them now.
async fn read_tokens(replica: &Replica, clock: &dyn Clock) -> Result<Arc<Tokens>, StartError> {
    let tokens = Arc::new(Tokens::default());
    tokens.remember(replica.noted.iter().cloned());
    let began = clock.boot_now();
    let rows = replica
        .pool
        .read(async |client| db::tokens::all(client).await)
        .await?;
    tokens.replace(rows, began);
    // Now, since a database restored in place fails every later read.
    feed::say_forgotten(&tokens, clock, &mut Vec::new());
    Ok(tokens)
}

/// The loops that keep what the replica holds in memory as the database and the
/// files have it: the tokens, the signing key and the certificate.
fn keep_current(
    store: &mut Store,
    certificate: Arc<Certificate>,
    tokens: Arc<Tokens>,
    clock: Arc<dyn Clock>,
    timings: &Timings,
    (notices, connections): (Arc<Notices>, Counter),
) {
    let replica = store.replica.clone();
    store.run_loop(feed::listen(
        replica.database.clone(),
        notices.clone(),
        timings.key_poll,
        connections,
    ));
    store.run_loop(feed::reload(Reload {
        database: replica.database.clone(),
        pool: replica.pool.clone(),
        owner: replica.owner.clone(),
        keks: replica.keks.clone(),
        kept: replica.kept.clone(),
        tokens,
        notices,
        clock: clock.clone(),
        token_poll: timings.token_poll,
        key_poll: timings.key_poll,
    }));
    store.run_loop(watch_certificate(
        certificate,
        replica,
        clock,
        timings.certificate_check,
    ));
}

/// Closes the connections that show no live token. `tokens` is what says
/// whether one still is; without it any that once was stays.
async fn sweep(admission: Arc<Admission>, tokens: Option<Arc<Tokens>>, clock: Arc<dyn Clock>) {
    let mut ticks = interval(SWEEP_EVERY);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        let now = system_time(clock.now_ms());
        let closed =
            admission.sweep(|id| tokens.as_ref().is_none_or(|tokens| tokens.live(id, now)));
        if closed > 0 {
            tracing::debug!(
                closed_count = closed,
                "closed connections with no live token"
            );
        }
    }
}

/// The ops listener, bound before anything is served.
struct OpsPort {
    listener: TcpListener,
    address: SocketAddr,
    /// `None` for plaintext.
    tls: Option<TlsAcceptor>,
}

impl OpsPort {
    async fn bind(config: &Config, api: &ServerConfig) -> Result<Self, StartError> {
        let refused = |source| StartError::Bind {
            address: format!("{} (ops.address)", config.ops.address),
            source,
        };
        let listener = TcpListener::bind(config.ops.address)
            .await
            .map_err(refused)?;
        let address = listener.local_addr().map_err(refused)?;
        // The API's identity, over HTTP/1.1 alone.
        let tls = config.ops.tls.then(|| {
            let mut tls = api.clone();
            tls.alpn_protocols = vec![b"http/1.1".to_vec()];
            TlsAcceptor::from(Arc::new(tls))
        });
        Ok(Self {
            listener,
            address,
            tls,
        })
    }
}

/// Serves the ops port, with the loops that look at what readiness asks.
/// Answers what tells it that the server is stopping.
fn serve_ops(store: &mut Store, port: OpsPort, ops: Ops) -> Arc<Health> {
    let (replica, health) = (ops.replica.clone(), ops.health.clone());
    store.run_loop(ops::watch_database(replica.clone(), health.clone()));
    store.run_loop(ops::watch_bucket(
        replica.clone(),
        replica.record_key.clone(),
        health.clone(),
    ));
    store.run_loop(ops::serve(port.listener, Arc::new(ops), port.tls));
    health
}

/// Gives each listener a loop of its own over one `intake`.
fn accept_on(store: &mut Store, listeners: Vec<TcpListener>, intake: &Intake) {
    for listener in listeners {
        store.run_loop(listener::accept(listener, intake.clone()));
    }
}

/// Says at each start which connections are not protected.
fn warn_of_plaintext(config: &Config) {
    if config.database.plaintext_ok && config.database.tls == DatabaseTls::Disable {
        tracing::warn!("database.plaintext_ok is set: the database is reached without TLS");
    }
    if config.bucket.plaintext_ok && config.bucket.endpoint.starts_with("http://") {
        tracing::warn!("bucket.plaintext_ok is set: the bucket is reached without TLS");
    }
}

async fn watch_certificate(
    certificate: Arc<Certificate>,
    replica: Arc<Replica>,
    clock: Arc<dyn Clock>,
    every: Duration,
) {
    let mut ticks = interval(every);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        certificate
            .refresh(&replica, system_time(clock.now_ms()))
            .await;
    }
}

/// A server that is serving. Dropping it does not stop it: [`ServerHandle::run`]
/// or [`ServerHandle::shutdown`] does.
pub struct ServerHandle {
    store: Arc<Store>,
    health: Arc<Health>,
    address: SocketAddr,
    ops_address: SocketAddr,
    certificate: Arc<Certificate>,
    closing: CancellationToken,
    calls: CancellationToken,
    cut: CancellationToken,
    /// Cancelled when the listener's task has ended.
    served: CancellationToken,
    task: AbortHandle,
    limits: ShutdownConfig,
    /// The places fetch plans walk their trees in, for a test to take.
    #[cfg(feature = "testing")]
    pub(crate) walks: Arc<Semaphore>,
}

impl ServerHandle {
    /// Where the API listens.
    pub fn api_addr(&self) -> SocketAddr {
        self.address
    }

    /// Where health, readiness and metrics are served.
    pub fn ops_addr(&self) -> SocketAddr {
        self.ops_address
    }

    /// The SPKI pin of the certificate presented now.
    pub fn pin(&self) -> String {
        self.certificate.pin()
    }

    /// The replica behind the listener.
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// Serves until `stop`, then drains and returns. Returns an error, having
    /// stopped serving, when the server can no longer keep its ownership or
    /// hear of revocations.
    pub async fn run(self, stop: impl Future<Output = ()>) -> Result<(), LoopEnded> {
        let ended = tokio::select! {
            () = stop => None,
            ended = self.store.stopped() => Some(ended),
            () = self.served.cancelled() => {
                Some(LoopEnded("the listener ended".to_owned()))
            }
        };
        match ended {
            None => {
                self.shutdown().await;
                Ok(())
            }
            Some(ended) => {
                self.close().await;
                Err(ended)
            }
        }
    }

    /// Turns readiness off, goes on accepting for `shutdown.drain`, then
    /// stops, and gives the calls in flight `shutdown.grace`.
    pub async fn shutdown(self) {
        self.health.stopping.store(true, Ordering::Relaxed);
        sleep(self.limits.drain).await;
        self.close().await;
    }

    async fn close(self) {
        self.health.stopping.store(true, Ordering::Relaxed);
        self.closing.cancel();
        if timeout(self.limits.grace, self.served.cancelled())
            .await
            .is_err()
        {
            tracing::warn!("ending what was still open after shutdown.grace");
        }
        // The calls first, so that each gets its answer, then the connections
        // that are still open a moment later.
        self.calls.cancel();
        let _ = timeout(ANSWERING, self.served.cancelled()).await;
        self.cut.cancel();
        let _ = timeout(ANSWERING, self.served.cancelled()).await;
        self.task.abort();
        self.store.close().await;
    }
}
