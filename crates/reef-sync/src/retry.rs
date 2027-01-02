//! When to send a request again (ADR 0127 decision 12).

use std::time::Duration;

use reef_client::remote::TlsFailure;
use tokio::time::Instant;
use tonic::{Code, Status};

/// The first wait between two attempts.
const FIRST_DELAY: Duration = Duration::from_millis(100);
/// The longest wait, and the longest `retry_after_ms` obeyed.
const MAX_DELAY: Duration = Duration::from_secs(30);
/// How long to keep trying with no progress. A store whose writer is being
/// taken over answers again after about 90 s.
pub(crate) const BUDGET: Duration = Duration::from_secs(120);

/// Whether `status` was made here from a failed connection rather than
/// answered by the store: only such a status has an error as its source.
pub(crate) fn transport(status: &Status) -> bool {
    std::error::Error::source(status).is_some()
}

/// The store's certificate was refused while connecting again. Nothing was
/// sent over that connection.
#[derive(Debug, thiserror::Error)]
#[error("the store's certificate was refused")]
pub(crate) struct CertificateRefused {
    pub(crate) url: String,
    pub(crate) failure: TlsFailure,
}

/// The refused certificate that made `status`, when one did.
pub(crate) fn refused_certificate(status: &Status) -> Option<&CertificateRefused> {
    let mut source = std::error::Error::source(status);
    while let Some(error) = source {
        if let Some(refused) = error.downcast_ref() {
            return Some(refused);
        }
        source = error.source();
    }
    None
}

/// Whether the same request, sent again, can get another answer. A failed
/// connection can, unless the store's certificate was refused. An
/// `unanchored_*` quota does not clear until the caller references objects it
/// already uploaded, so it is not retried.
pub(crate) fn retryable(status: &Status) -> bool {
    if transport(status) {
        return refused_certificate(status).is_none();
    }
    match status.code() {
        Code::Unavailable | Code::DeadlineExceeded => true,
        Code::ResourceExhausted => unanchored_limit(status).is_none(),
        _ => false,
    }
}

/// The `limit` of a `RESOURCE_EXHAUSTED` over objects no ref reaches.
pub(crate) fn unanchored_limit(status: &Status) -> Option<String> {
    if status.code() != Code::ResourceExhausted {
        return None;
    }
    let limit = reef_api::error::detail(status)?.metadata.remove("limit")?;
    limit.starts_with("unanchored_").then_some(limit)
}

fn retry_after(status: &Status) -> Duration {
    reef_api::error::detail(status)
        .and_then(|detail| detail.metadata.get("retry_after_ms")?.parse().ok())
        .map_or(Duration::ZERO, Duration::from_millis)
}

/// The waits of one call: exponential with full jitter, within a budget that
/// each step of progress restarts.
pub(crate) struct Backoff {
    delay: Duration,
    progressed_at: Instant,
    budget: Duration,
}

impl Backoff {
    pub(crate) fn new() -> Backoff {
        Backoff::within(BUDGET)
    }

    /// As [`Backoff::new`], keeping on for `budget` with no progress.
    pub(crate) fn within(budget: Duration) -> Backoff {
        Backoff {
            delay: FIRST_DELAY,
            progressed_at: Instant::now(),
            budget,
        }
    }

    /// The call got further: start the budget and the delays again.
    pub(crate) fn progressed(&mut self) {
        *self = Backoff::within(self.budget);
    }

    /// Whether the budget is spent.
    pub(crate) fn spent(&self) -> bool {
        self.progressed_at.elapsed() >= self.budget
    }

    /// Waits before the next attempt after `status`; `false`, without
    /// waiting, once the budget is spent.
    pub(crate) async fn wait(&mut self, status: Option<&Status>) -> bool {
        let left = self.budget.saturating_sub(self.progressed_at.elapsed());
        if left.is_zero() {
            return false;
        }
        let jitter = rand::random_range(Duration::ZERO..=self.delay);
        let asked = status.map_or(Duration::ZERO, retry_after).min(MAX_DELAY);
        self.delay = (self.delay * 2).min(MAX_DELAY);
        tokio::time::sleep(jitter.max(asked).min(left)).await;
        true
    }
}
