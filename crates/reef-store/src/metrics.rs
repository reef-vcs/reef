//! `reef_store_*`, in `OpenMetrics` text (ADR 0129 decision 14). No label names
//! a repository, a token or an address, so their number is fixed and nothing
//! private is on the port.

use std::collections::HashMap;
use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use prometheus_client::encoding::EncodeLabelSet;
use prometheus_client::encoding::text::encode;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::metrics::histogram::Histogram;
use prometheus_client::metrics::info::Info;
use prometheus_client::registry::Registry;
use reef_api::store::auth::TokenState;
use reef_objects::ObjectId;
use reef_store_core::names::RepoId;
use tokio::time::Instant;
use tonic::body::Body;
use tonic::codegen::{Service, http};

use crate::limits::address_of;

/// Between two warnings that one bound is refusing.
const WARN_EVERY: Duration = Duration::from_secs(10);
/// Every `limit` and `state` a refusal is counted under.
const LIMITS: [&str; 16] = [
    "connections",
    "connections_per_address",
    "handshakes_per_address",
    "backoff",
    "calls_per_token",
    "writes_per_repository",
    "assemblies",
    "unanchored_objects",
    "unanchored_bytes",
    "unanchored_edge_bytes",
    "partial_bytes",
    "fetch_streams_per_token",
    "fetch_streams_per_repository",
    "fetch_memory",
    "fetch_walk",
    "fetch_wide",
];
const STATES: [TokenState; 3] = [
    TokenState::Unknown,
    TokenState::Expired,
    TokenState::Revoked,
];

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct MethodLabels {
    method: &'static str,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct CallLabels {
    method: &'static str,
    code: String,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct StateLabels {
    state: &'static str,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct LimitLabels {
    limit: &'static str,
}

/// When each warning was last said, so that each is said now and then.
#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<HashMap<&'static str, Instant>>>);

impl Warnings {
    /// Whether the warning named `of` has not been said for [`WARN_EVERY`].
    fn due(&self, of: &'static str) -> bool {
        let now = Instant::now();
        let mut said = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let due = said
            .get(of)
            .is_none_or(|at| now.duration_since(*at) >= WARN_EVERY);
        if due {
            said.insert(of, now);
        }
        due
    }
}

/// What the replica itself counts, below the listener: its writes, its objects
/// and the refusals it makes.
#[derive(Clone)]
pub(crate) struct StoreMetrics {
    pub(crate) objects_stored: Counter,
    pub(crate) object_bytes_stored: Counter,
    pub(crate) bucket_corrupt: Counter,
    pub(crate) stream_frames: Counter,
    pub(crate) stream_bytes: Counter,
    stream_stalls: Counter,
    stream_closes: Counter,
    pub(crate) transaction_seconds: Histogram,
    pub(crate) db_errors: Counter,
    resource_refusals: Family<LimitLabels, Counter>,
    warnings: Warnings,
}

impl StoreMetrics {
    pub(crate) fn register(r: &mut Registry) -> Self {
        let [
            objects_stored,
            object_bytes_stored,
            bucket_corrupt,
            db_errors,
            stream_frames,
            stream_bytes,
            stream_stalls,
            stream_closes,
        ]: [Counter; 8] = Default::default();
        let transaction_seconds = Histogram::new([
            0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
        ]);
        let resource_refusals = Family::<LimitLabels, Counter>::default();
        r.register(
            "reef_store_objects_stored",
            "Objects stored",
            objects_stored.clone(),
        );
        r.register(
            "reef_store_object_bytes_stored",
            "Bytes of the objects stored",
            object_bytes_stored.clone(),
        );
        r.register(
            "reef_store_bucket_corrupt",
            "Objects whose bytes in the bucket are gone or are not theirs",
            bucket_corrupt.clone(),
        );
        r.register(
            "reef_store_stream_frames",
            "Frames fetch streams sent",
            stream_frames.clone(),
        );
        r.register(
            "reef_store_stream_bytes",
            "Object bytes fetch streams sent",
            stream_bytes.clone(),
        );
        r.register(
            "reef_store_stream_stalls",
            "Fetch streams ended because their reader took no frame",
            stream_stalls.clone(),
        );
        r.register(
            "reef_store_stream_connections_closed",
            "Connections closed because a fetch stream's ending was not taken",
            stream_closes.clone(),
        );
        r.register(
            "reef_store_db_transaction_seconds",
            "How long a write transaction took",
            transaction_seconds.clone(),
        );
        r.register(
            "reef_store_db_errors",
            "Requests that failed on the database",
            db_errors.clone(),
        );
        r.register(
            "reef_store_resource_refusals",
            "Connections and calls refused at a bound",
            resource_refusals.clone(),
        );
        Self {
            objects_stored,
            object_bytes_stored,
            bucket_corrupt,
            stream_frames,
            stream_bytes,
            stream_stalls,
            stream_closes,
            transaction_seconds,
            db_errors,
            resource_refusals,
            warnings: Warnings::default(),
        }
    }

    /// Counts a fetch stream whose reader took nothing.
    pub(crate) fn stream_stalled(&self, repository: RepoId) {
        self.stream_stalls.inc();
        if self.warnings.due("stream_stall") {
            tracing::warn!(repository_id = %repository, "a fetch's reader takes no frame");
        }
    }

    /// Counts a connection closed to free what a fetch stream held.
    pub(crate) fn stream_closed_connection(&self, repository: RepoId) {
        self.stream_closes.inc();
        if self.warnings.due("stream_close") {
            tracing::warn!(
                repository_id = %repository,
                "closed a connection whose reader takes no ending"
            );
        }
    }

    /// Counts an object whose bytes the bucket lost or altered, and says so
    /// now and then: any reader can ask for it again.
    pub(crate) fn corrupt(&self, repository: RepoId, object: ObjectId) {
        self.bucket_corrupt.inc();
        if self.warnings.due("bucket_corrupt") {
            tracing::error!(
                repository_id = %repository,
                object_id = %object.hex(),
                "the bucket holds no bytes of this object, or other bytes"
            );
        }
    }

    /// Counts a call refused at the bound named `limit`, and says so now and
    /// then, with the repository it was for, which no metric carries.
    pub(crate) fn refused(&self, limit: &'static str, repository: RepoId) {
        self.resource_refusals
            .get_or_create(&LimitLabels { limit })
            .inc();
        if self.warnings.due(limit) {
            tracing::warn!(limit, repository_id = %repository, "refusing at a bound");
        }
    }
}

/// The values read when the metrics are asked for.
pub(crate) struct Now {
    pub(crate) connections: usize,
    pub(crate) backoff_addresses: usize,
    pub(crate) owner_valid: bool,
    pub(crate) blocked_repositories: i64,
    pub(crate) pool_in_use: usize,
    pub(crate) pool_idle: usize,
    pub(crate) pool_waiting: usize,
}

/// One replica's metrics.
pub(crate) struct Metrics {
    registry: Registry,
    requests: Family<CallLabels, Counter>,
    seconds: Family<MethodLabels, Histogram>,
    in_flight: Family<MethodLabels, Gauge>,
    auth_refusals: Family<StateLabels, Counter>,
    resource_refusals: Family<LimitLabels, Counter>,
    pub(crate) handshake_failures: Counter,
    proxy_refusals: Counter,
    pub(crate) feed_connections: Counter,
    connections: Gauge,
    backoff_addresses: Gauge,
    owner_valid: Gauge,
    blocked_repositories: Gauge,
    pool: Family<StateLabels, Gauge>,
    warnings: Warnings,
}

impl Metrics {
    /// The server's metrics beside those already in `registry`, `store`'s
    /// among them.
    #[allow(
        clippy::too_many_lines,
        reason = "one registration after another, each with its help text"
    )]
    pub(crate) fn register(mut registry: Registry, store: &StoreMetrics) -> Arc<Self> {
        let requests = Family::<CallLabels, Counter>::default();
        let seconds = Family::<MethodLabels, Histogram>::new_with_constructor(|| {
            Histogram::new([
                0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
            ])
        });
        let in_flight = Family::<MethodLabels, Gauge>::default();
        let auth_refusals = Family::<StateLabels, Counter>::default();
        let resource_refusals = store.resource_refusals.clone();
        let [handshake_failures, proxy_refusals, feed_connections]: [Counter; 3] =
            Default::default();
        let [
            connections,
            backoff_addresses,
            owner_valid,
            blocked_repositories,
        ]: [Gauge; 4] = Default::default();
        let pool = Family::<StateLabels, Gauge>::default();
        // A rate over a series does not count its first value.
        for limit in LIMITS {
            drop(resource_refusals.get_or_create(&LimitLabels { limit }));
        }
        for state in STATES {
            let state = state.as_str();
            drop(auth_refusals.get_or_create(&StateLabels { state }));
        }
        let build = Info::new([
            ("version", env!("CARGO_PKG_VERSION").to_owned()),
            ("store_revision", reef_api::STORE_REVISION.to_string()),
            ("api_revision", reef_api::API_REVISION.to_string()),
        ]);

        let r = &mut registry;
        r.register("reef_store_build", "This build", build);
        r.register(
            "reef_store_rpc_requests",
            "Calls answered",
            requests.clone(),
        );
        r.register(
            "reef_store_rpc_duration_seconds",
            "How long a call took to answer",
            seconds.clone(),
        );
        r.register(
            "reef_store_rpc_in_flight",
            "Calls in flight",
            in_flight.clone(),
        );
        r.register(
            "reef_store_auth_refusals",
            "Calls refused for their token",
            auth_refusals.clone(),
        );
        r.register(
            "reef_store_tls_handshake_failures",
            "TLS handshakes that failed or took too long",
            handshake_failures.clone(),
        );
        r.register(
            "reef_store_proxy_refusals",
            "Connections from a trusted proxy without a usable PROXY protocol v2 header",
            proxy_refusals.clone(),
        );
        r.register(
            "reef_store_feed_connections",
            "Connections made to listen for notices",
            feed_connections.clone(),
        );
        r.register(
            "reef_store_connections",
            "Open connections",
            connections.clone(),
        );
        r.register(
            "reef_store_backoff_addresses",
            "Addresses in backoff",
            backoff_addresses.clone(),
        );
        r.register(
            "reef_store_owner_valid",
            "1 while this replica may write",
            owner_valid.clone(),
        );
        r.register(
            "reef_store_blocked_repositories",
            "Repositories blocked by a ledger conflict",
            blocked_repositories.clone(),
        );
        r.register(
            "reef_store_db_pool_connections",
            "Pooled database connections, and requests waiting for one",
            pool.clone(),
        );
        Arc::new(Self {
            registry,
            requests,
            seconds,
            in_flight,
            auth_refusals,
            resource_refusals,
            handshake_failures,
            proxy_refusals,
            feed_connections,
            connections,
            backoff_addresses,
            owner_valid,
            blocked_repositories,
            pool,
            warnings: Warnings::default(),
        })
    }

    pub(crate) fn auth_refused(&self, state: &'static str) {
        self.auth_refusals
            .get_or_create(&StateLabels { state })
            .inc();
    }

    /// Counts a refusal at the bound named `limit`, and says so now and then,
    /// with the address that met it, which no metric carries.
    pub(crate) fn refused(&self, limit: &'static str, address: Option<IpAddr>) {
        self.resource_refusals
            .get_or_create(&LimitLabels { limit })
            .inc();
        if self.warnings.due(limit) {
            let address = address.map(|ip| tracing::field::display(address_of(ip)));
            tracing::warn!(limit, address, "refusing at a bound");
        }
    }

    /// Counts a connection from the trusted proxy at `peer` that had no usable
    /// header, and says so now and then.
    pub(crate) fn proxy_refused(&self, peer: IpAddr, why: &str) {
        self.proxy_refusals.inc();
        if self.warnings.due("proxy_header") {
            tracing::warn!(
                address = %address_of(peer),
                error = why,
                "a trusted proxy's connection was refused"
            );
        }
    }

    /// The text `GET /metrics` answers.
    pub(crate) fn text(&self, now: &Now) -> Result<String, std::fmt::Error> {
        let as_i64 = |value: usize| i64::try_from(value).unwrap_or(i64::MAX);
        self.connections.set(as_i64(now.connections));
        self.backoff_addresses.set(as_i64(now.backoff_addresses));
        self.owner_valid.set(i64::from(now.owner_valid));
        self.blocked_repositories.set(now.blocked_repositories);
        for (state, value) in [
            ("in_use", now.pool_in_use),
            ("idle", now.pool_idle),
            ("waiting", now.pool_waiting),
        ] {
            self.pool
                .get_or_create(&StateLabels { state })
                .set(as_i64(value));
        }
        let mut text = String::new();
        encode(&mut text, &self.registry)?;
        Ok(text)
    }
}

/// The method a path names, if the API declares it.
fn method(path: &str) -> &'static str {
    reef_api::store_methods()
        .chain(reef_api::methods())
        .find(|known| *known == path)
        .unwrap_or("other")
}

/// The status a response's headers carry: none is `OK`, whose status follows
/// the body.
fn code(response: &http::Response<Body>) -> String {
    let code = response
        .headers()
        .get("grpc-status")
        .map_or(tonic::Code::Ok, |value| {
            tonic::Code::from_bytes(value.as_bytes())
        });
    format!("{code:?}")
}

/// A call in flight, counted until it is answered or given up.
struct InFlight(Gauge);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.dec();
    }
}

/// The outermost layer: every call, however it is answered.
#[derive(Clone)]
pub(crate) struct Measure(pub(crate) Arc<Metrics>);

impl<S> tower::Layer<S> for Measure {
    type Service = Measured<S>;

    fn layer(&self, inner: S) -> Measured<S> {
        Measured {
            inner,
            metrics: self.0.clone(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Measured<S> {
    inner: S,
    metrics: Arc<Metrics>,
}

impl<S> Service<http::Request<Body>> for Measured<S>
where
    S: Service<http::Request<Body>, Response = http::Response<Body>> + Clone + Send + 'static,
    S::Future: Send + 'static,
    S::Error: Send + 'static,
{
    type Response = http::Response<Body>;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: http::Request<Body>) -> Self::Future {
        let method = method(request.uri().path());
        let metrics = self.metrics.clone();
        // The service that was polled ready serves this request.
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        Box::pin(async move {
            let gauge = metrics
                .in_flight
                .get_or_create(&MethodLabels { method })
                .clone();
            gauge.inc();
            let _counted = InFlight(gauge);
            let started = Instant::now();
            let answered = inner.call(request).await;
            metrics
                .seconds
                .get_or_create(&MethodLabels { method })
                .observe(started.elapsed().as_secs_f64());
            if let Ok(response) = &answered {
                let code = code(response);
                metrics
                    .requests
                    .get_or_create(&CallLabels { method, code })
                    .inc();
            }
            answered
        })
    }
}
