//! Faults a test arms on the store's unary calls: an answer lost after the
//! call ran, the call refused before it ran, an answer that never comes, or a
//! call that waits for the test before it runs. A method can also be down, or
//! have one of its calls rejected for what it asks.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};

use reef_store_core::errors::unavailable_cause;
use tokio::sync::oneshot;
use tonic::body::Body;
use tonic::codegen::{Service, http};

/// The `retry_after_ms` of a faulted call: long enough, on a paused clock,
/// for a test to act before the client's next request.
const RETRY_AFTER_MS: u64 = 1000;

pub(crate) enum Fault {
    LoseAnswer,
    Refuse,
    /// `INVALID_ARGUMENT`, without running the call.
    Reject,
    /// Never answers, having run the call or not, and says when it got there.
    Stall {
        run: bool,
        reached: oneshot::Sender<()>,
    },
    /// Says when the call got here, and runs it once released.
    Hold {
        reached: oneshot::Sender<()>,
        release: oneshot::Receiver<()>,
    },
}

/// The unary calls seen, and the faults waiting for later ones.
#[derive(Default)]
pub(crate) struct Faults {
    /// Each call's method, in the order they arrived.
    pub(crate) calls: Vec<String>,
    armed: BTreeMap<usize, Fault>,
    /// Methods whose every call is refused as unavailable.
    pub(crate) down: BTreeSet<String>,
    /// For a method, how many of its calls from now until the one rejected.
    pub(crate) reject: BTreeMap<String, usize>,
}

impl Faults {
    /// Applies `fault` to the `nth` unary call from now; 1 is the next.
    pub(crate) fn arm(&mut self, nth: usize, fault: Fault) {
        self.armed.insert(self.calls.len() + nth, fault);
    }

    fn next_call(&mut self, path: &str) -> Option<Fault> {
        let method = path.rsplit('/').next().unwrap_or(path);
        self.calls.push(method.to_owned());
        if self.down.contains(method) {
            return Some(Fault::Refuse);
        }
        if let Some(left) = self.reject.get_mut(method) {
            *left = left.saturating_sub(1);
            if *left == 0 {
                self.reject.remove(method);
                return Some(Fault::Reject);
            }
        }
        self.armed.remove(&self.calls.len())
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
                    .next_call(request.uri().path())
            })
            .flatten();
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        Box::pin(async move {
            let unavailable = || unavailable_cause("injected_fault", RETRY_AFTER_MS).into_http();
            match fault {
                Some(Fault::Refuse) => Ok(unavailable()),
                Some(Fault::Reject) => {
                    Ok(tonic::Status::invalid_argument("rejected by the test").into_http())
                }
                Some(Fault::LoseAnswer) => {
                    inner.call(request).await?;
                    Ok(unavailable())
                }
                Some(Fault::Stall { run, reached }) => {
                    if run {
                        inner.call(request).await?;
                    }
                    let _ = reached.send(());
                    std::future::pending().await
                }
                Some(Fault::Hold { reached, release }) => {
                    let _ = reached.send(());
                    let _ = release.await;
                    inner.call(request).await
                }
                None => inner.call(request).await,
            }
        })
    }
}
