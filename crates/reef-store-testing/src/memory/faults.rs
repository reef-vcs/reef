//! Faults a test arms on the store's unary calls: an answer lost after the
//! call ran, or the call refused before it ran.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};

use reef_store_core::errors::unavailable_cause;
use tonic::body::Body;
use tonic::codegen::{Service, http};

/// The `retry_after_ms` of a faulted call: long enough, on a paused clock,
/// for a test to act before the client's next request.
const RETRY_AFTER_MS: u64 = 1000;

#[derive(Clone, Copy)]
pub(crate) enum Fault {
    LoseAnswer,
    Refuse,
}

/// The unary calls seen, and the faults waiting for later ones.
#[derive(Default)]
pub(crate) struct Faults {
    seen: usize,
    armed: BTreeMap<usize, Fault>,
}

impl Faults {
    /// Applies `fault` to the `nth` unary call from now; 1 is the next.
    pub(crate) fn arm(&mut self, nth: usize, fault: Fault) {
        self.armed.insert(self.seen + nth, fault);
    }

    fn next_call(&mut self) -> Option<Fault> {
        self.seen += 1;
        self.armed.remove(&self.seen)
    }
}

fn unary(path: &str) -> bool {
    !matches!(
        path.rsplit('/').next(),
        Some("FetchObjects" | "FetchCommits" | "SubscribeStoreOperations")
    )
}

#[derive(Clone)]
pub(crate) struct FaultLayer(pub(crate) Arc<Mutex<Faults>>);

impl<S> tower::Layer<S> for FaultLayer {
    type Service = Faulty<S>;

    fn layer(&self, inner: S) -> Faulty<S> {
        Faulty {
            inner,
            faults: Arc::clone(&self.0),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Faulty<S> {
    inner: S,
    faults: Arc<Mutex<Faults>>,
}

impl<S> Service<http::Request<Body>> for Faulty<S>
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
        let fault = unary(request.uri().path())
            .then(|| {
                self.faults
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .next_call()
            })
            .flatten();
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        Box::pin(async move {
            let unavailable = || unavailable_cause("injected_fault", RETRY_AFTER_MS).into_http();
            match fault {
                Some(Fault::Refuse) => Ok(unavailable()),
                Some(Fault::LoseAnswer) => {
                    inner.call(request).await?;
                    Ok(unavailable())
                }
                None => inner.call(request).await,
            }
        })
    }
}
