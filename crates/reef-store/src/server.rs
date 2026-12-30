//! [`Server`]: a replica and its listener.

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use reef_api::store::auth::{Authenticator, Authorizer, ScopeAuthorizer};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::AbortHandle;
use tokio::time::{MissedTickBehavior, interval, sleep, timeout};
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;
use tonic::codegen::tokio_stream::wrappers::ReceiverStream;

use crate::auth::{TokenAuthenticator, Tokens};
use crate::bucket::{Bucket, S3Bucket};
use crate::clock::{Clock, SystemClock};
use crate::config::{Config, DatabaseTls, ShutdownConfig};
use crate::listener::{self, HANDSHAKE_TIMEOUT, Intake, MAX_HANDSHAKES};
use crate::service::{self, Bounds, DEADLINE};
use crate::store::{Knobs, LoopEnded, StartError, Store, system_time};
use crate::subscribe::feed::{self, Notices};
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
    /// Between two looks at the signing key, and at the notice connection.
    pub key_poll: Duration,
    /// Between two looks at the certificate.
    pub certificate_check: Duration,
    /// What `listen.address` resolves to, in place of the lookup.
    pub resolved: Option<Vec<SocketAddr>>,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            replica: Knobs::default(),
            handshake: HANDSHAKE_TIMEOUT,
            deadline: DEADLINE,
            token_poll: Duration::from_secs(30),
            key_poll: Duration::from_secs(5),
            certificate_check: Duration::from_secs(60),
            resolved: None,
        }
    }
}

/// The store server.
pub struct Server;

impl Server {
    /// Starts a replica over an initialized store and serves it on
    /// `listen.address`, which has to be a loopback address.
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
        let addresses = listener::loopback(&config.listen.address, timings.resolved).await?;
        warn_of_plaintext(config);
        let bucket = match bucket {
            Some(bucket) => bucket,
            None => Arc::new(S3Bucket::new(&config.bucket)?),
        };
        let mut store = Store::start(
            config,
            bucket,
            clock.clone(),
            authorizer.clone(),
            timings.replica,
        )
        .await?;
        let replica = store.replica.clone();
        let now = system_time(clock.now_ms());
        let certificate = Arc::new(Certificate::load(&config.tls, &replica, now).await?);
        let tls = tls::server_config(certificate.clone())?;
        let tokens = Arc::new(Tokens::default());
        tokens.replace(feed::read_tokens(&replica.pool).await?);
        let authenticator = authenticator
            .unwrap_or_else(|| Arc::new(TokenAuthenticator::new(tokens.clone(), clock.clone())));

        let bind = |source| StartError::Bind {
            address: config.listen.address.clone(),
            source,
        };
        let listener = TcpListener::bind(&addresses[..]).await.map_err(bind)?;
        let address = listener.local_addr().map_err(bind)?;

        let closing = CancellationToken::new();
        let abort = CancellationToken::new();
        let (connections, incoming) = mpsc::channel(MAX_HANDSHAKES);
        let notices = Arc::new(Notices::default());
        store.run_loop(feed::listen(
            replica.database.clone(),
            notices.clone(),
            timings.key_poll,
        ));
        store.run_loop(feed::reload(
            replica.clone(),
            tokens,
            notices,
            timings.token_poll,
            timings.key_poll,
        ));
        store.run_loop(watch_certificate(
            certificate.clone(),
            replica,
            clock,
            timings.certificate_check,
        ));
        store.run_loop(listener::accept(Intake {
            listener,
            acceptor: TlsAcceptor::from(Arc::new(tls)),
            handshake_timeout: timings.handshake,
            closing: closing.clone(),
            abort: abort.clone(),
            connections,
        }));

        let store = Arc::new(store);
        let bounds = Bounds {
            deadline: timings.deadline,
            abort: abort.clone(),
        };
        let router = service::router(authenticator, authorizer, store.clone(), bounds);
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
        Ok(ServerHandle {
            store,
            address,
            certificate,
            closing,
            abort,
            served,
            task: task.abort_handle(),
            limits: config.shutdown,
        })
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
    replica: Arc<crate::store::Replica>,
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
    address: SocketAddr,
    certificate: Arc<Certificate>,
    closing: CancellationToken,
    abort: CancellationToken,
    /// Cancelled when the listener's task has ended.
    served: CancellationToken,
    task: AbortHandle,
    limits: ShutdownConfig,
}

impl ServerHandle {
    /// Where the API listens.
    pub fn api_addr(&self) -> SocketAddr {
        self.address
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

    /// Goes on accepting for `shutdown.drain`, then stops, and gives the
    /// calls in flight `shutdown.grace`.
    pub async fn shutdown(self) {
        sleep(self.limits.drain).await;
        self.close().await;
    }

    async fn close(self) {
        self.closing.cancel();
        if timeout(self.limits.grace, self.served.cancelled())
            .await
            .is_err()
        {
            tracing::warn!("ending what was still open after shutdown.grace");
        }
        self.abort.cancel();
        let _ = timeout(Duration::from_secs(1), self.served.cancelled()).await;
        self.task.abort();
        self.store.close().await;
    }
}
