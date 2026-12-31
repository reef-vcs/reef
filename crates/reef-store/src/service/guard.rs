//! What each call's token tells the limits (ADR 0129 decision 13): whether the
//! connection and its address showed a live token, and how many calls the
//! token has in flight.
//!
//! It asks the authenticator what the auth layer asks next, so that it knows
//! the answer without reading it back off a response.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use reef_api::store::auth::{AuthError, Authenticator, TokenState, bearer_of};
use reef_store_core::errors::exhausted;
use tonic::body::Body;
use tonic::codegen::{Service, http};

use crate::limits::{Peer, Slots};
use crate::metrics::Metrics;
use crate::store::RETRY_AFTER_MS;

/// Sits outside the auth layer, and refuses only what is over a bound.
#[derive(Clone)]
pub(crate) struct Guard {
    pub(crate) authenticator: Arc<dyn Authenticator>,
    /// The calls each token has in flight.
    pub(crate) calls: Arc<Slots>,
    pub(crate) metrics: Arc<Metrics>,
}

impl<S> tower::Layer<S> for Guard {
    type Service = Guarded<S>;

    fn layer(&self, inner: S) -> Guarded<S> {
        Guarded {
            inner,
            guard: self.clone(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Guarded<S> {
    inner: S,
    guard: Guard,
}

impl<S> Service<http::Request<Body>> for Guarded<S>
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
        let path = request.uri().path();
        // Only a declared method takes a token.
        let declared = reef_api::store_access(path)
            .or_else(|| reef_api::access(path))
            .is_some();
        let mut held = None;
        if declared {
            let peer = request.extensions().get::<Peer>();
            let judged = request
                .headers()
                .get(http::header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .and_then(bearer_of)
                .ok_or(AuthError::TokenInvalid {
                    state: TokenState::Unknown,
                })
                .and_then(|bearer| self.guard.authenticator.authenticate(bearer));
            match judged {
                Ok(caller) => {
                    if let Some(peer) = peer {
                        peer.live(&caller.token_id);
                    }
                    let Some(permit) = self.guard.calls.take(&caller.token_id) else {
                        self.guard.metrics.refused("calls_per_token", None);
                        return Box::pin(async {
                            Ok(exhausted("calls_per_token", RETRY_AFTER_MS).into_http())
                        });
                    };
                    held = Some(permit);
                }
                Err(AuthError::TokenInvalid { state }) => {
                    self.guard.metrics.auth_refused(state.as_str());
                    if let Some(address) = peer.and_then(Peer::refused) {
                        tracing::warn!(address = %address, "an address is in backoff");
                    }
                }
                Err(_) => {}
            }
        }
        // The service that was polled ready serves this request.
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        Box::pin(async move {
            let _held = held;
            inner.call(request).await
        })
    }
}
