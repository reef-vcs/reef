//! The gRPC router (ADR 0129 decision 13): authentication outermost, then the
//! bounds on a call, then the services. The other four services of the
//! protocol are not registered yet, so they answer `UNIMPLEMENTED`.

mod repository;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use reef_api::store::auth::{AuthLayer, Authenticator, Authorizer};
use reef_api::store::v1::repository_service_server::RepositoryServiceServer;
use reef_api::v1::ErrorKind;
use reef_store_core::errors::{failure, unavailable};
use reef_store_core::grpc::NotImplementedLayer;
use tokio_util::sync::CancellationToken;
use tonic::body::Body;
use tonic::codegen::{Service, http};
use tonic::transport::server::{Router, Server};
use tower::layer::util::{Identity, Stack};

use crate::store::{RETRY_AFTER_MS, Store};

/// How long a call may take until it answers.
pub(crate) const DEADLINE: Duration = Duration::from_secs(30);
/// Above the 1,000 subscriptions a connection may hold, so none waits.
const MAX_CONCURRENT_STREAMS: u32 = 1100;
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);
const KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(20);

type Layers = Stack<NotImplementedLayer, Stack<Bounds, Stack<AuthLayer, Identity>>>;

pub(crate) fn router(
    authenticator: Arc<dyn Authenticator>,
    authorizer: Arc<dyn Authorizer>,
    store: Arc<Store>,
    bounds: Bounds,
) -> Router<Layers> {
    Server::builder()
        .http2_keepalive_interval(Some(KEEPALIVE_INTERVAL))
        .http2_keepalive_timeout(Some(KEEPALIVE_TIMEOUT))
        .max_concurrent_streams(Some(MAX_CONCURRENT_STREAMS))
        .layer(AuthLayer::new(authenticator, authorizer))
        .layer(bounds)
        .layer(NotImplementedLayer)
        .add_service(RepositoryServiceServer::new(repository::Repositories(
            store,
        )))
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
