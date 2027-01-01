//! The gRPC router (ADR 0129 decision 13): the metrics outermost, so that they
//! count every answer, then the age of the tokens, the bounds a token is held
//! to, authentication, the bounds on a call, and the services. The other three
//! services of the protocol are not registered yet, so they answer
//! `UNIMPLEMENTED`.

mod guard;
mod objects;
mod repository;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use reef_api::store::auth::{AuthLayer, Authenticator, Authorizer};
use reef_api::store::v1::object_service_server::ObjectServiceServer;
use reef_api::store::v1::repository_service_server::RepositoryServiceServer;
use reef_api::v1::ErrorKind;
use reef_store_core::errors::{failure, unavailable, unavailable_cause};
use reef_store_core::grpc::NotImplementedLayer;
use tokio_util::sync::CancellationToken;
use tonic::body::Body;
use tonic::codec::CompressionEncoding;
use tonic::codegen::{Service, http};
use tonic::transport::server::{Router, Server};
use tower::layer::util::{Identity, Stack};

use crate::auth::Tokens;
use crate::clock::Clock;
use crate::metrics::Measure;
use crate::store::RETRY_AFTER_MS;
pub(crate) use guard::Guard;
pub(crate) use repository::Served;

/// How long a call may take until it answers.
pub(crate) const DEADLINE: Duration = Duration::from_secs(30);
/// Above the 1,000 subscriptions a connection may hold, so none waits.
const MAX_CONCURRENT_STREAMS: u32 = 1100;
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);
const KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(20);

type Layers = Stack<
    NotImplementedLayer,
    Stack<Bounds, Stack<AuthLayer, Stack<Guard, Stack<Recent, Stack<Measure, Identity>>>>>,
>;

pub(crate) fn router(
    measure: Measure,
    recent: Recent,
    guard: Guard,
    (authenticator, authorizer): (Arc<dyn Authenticator>, Arc<dyn Authorizer>),
    bounds: Bounds,
    served: Served,
) -> Router<Layers> {
    Server::builder()
        .http2_keepalive_interval(Some(KEEPALIVE_INTERVAL))
        .http2_keepalive_timeout(Some(KEEPALIVE_TIMEOUT))
        .max_concurrent_streams(Some(MAX_CONCURRENT_STREAMS))
        .layer(measure)
        .layer(recent)
        .layer(guard)
        .layer(AuthLayer::new(authenticator, authorizer))
        .layer(bounds)
        .layer(NotImplementedLayer)
        .add_service(RepositoryServiceServer::new(served.clone()))
        .add_service(
            ObjectServiceServer::new(served)
                .accept_compressed(CompressionEncoding::Zstd)
                .send_compressed(CompressionEncoding::Zstd),
        )
}

/// Refuses every call while the tokens held are too old to judge one by (ADR
/// 0129 decision 12), before the call's token is looked at: among what a
/// replica has not read may be that token's revocation. The age is judged as a
/// call arrives, so one already accepted goes on.
///
/// `None` where the server was given an authenticator of its own.
#[derive(Clone)]
pub(crate) struct Recent(pub(crate) Option<Arc<Age>>);

/// The tokens held, and how old they may be.
pub(crate) struct Age {
    pub(crate) tokens: Arc<Tokens>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) limit: Duration,
}

impl<S> tower::Layer<S> for Recent {
    type Service = RecentlyRead<S>;

    fn layer(&self, inner: S) -> RecentlyRead<S> {
        RecentlyRead {
            inner,
            recent: self.clone(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct RecentlyRead<S> {
    inner: S,
    recent: Recent,
}

impl<S> Service<http::Request<Body>> for RecentlyRead<S>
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
        let too_old = self
            .recent
            .0
            .as_ref()
            .is_some_and(|age| age.tokens.older_than(age.clock.boot_now(), age.limit));
        if too_old {
            return Box::pin(async {
                Ok(unavailable_cause("tokens_unread", RETRY_AFTER_MS).into_http())
            });
        }
        // The service that was polled ready serves this request.
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        Box::pin(inner.call(request))
    }
}

/// The limit on a call: its deadline, and the end of the time a stopping
/// server gives. A stream's covers only its first answer.
#[derive(Clone)]
pub(crate) struct Bounds {
    pub(crate) deadline: Duration,
    /// Cancelled once a stopping server's grace is over.
    pub(crate) ended: CancellationToken,
}

impl<S> tower::Layer<S> for Bounds {
    type Service = Bounded<S>;

    fn layer(&self, inner: S) -> Bounded<S> {
        Bounded {
            inner,
            bounds: self.clone(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Bounded<S> {
    inner: S,
    bounds: Bounds,
}

impl<S> Service<http::Request<Body>> for Bounded<S>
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
        let Bounds { deadline, ended } = self.bounds.clone();
        // The service that was polled ready serves this request.
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        Box::pin(async move {
            tokio::select! {
                () = ended.cancelled() => Ok(unavailable(RETRY_AFTER_MS).into_http()),
                answered = tokio::time::timeout(deadline, inner.call(request)) => {
                    answered.unwrap_or_else(|_| {
                        let status = failure(
                            tonic::Code::DeadlineExceeded,
                            ErrorKind::Unavailable,
                            "",
                            "the store did not answer in time",
                            [("retry_after_ms".to_owned(), RETRY_AFTER_MS.to_string())].into(),
                        );
                        Ok(status.into_http())
                    })
                }
            }
        })
    }
}
