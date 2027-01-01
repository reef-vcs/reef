//! [`Client`]: what every bucket request goes through.

use std::future::Future;
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use hyper::body::Bytes;
use prometheus_client::encoding::EncodeLabelSet;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::histogram::Histogram;
use prometheus_client::registry::Registry;
use reef_error::{Classify, ErrorKind};
use ring::rand::SecureRandom as _;
use tokio::sync::Semaphore;
use tokio::time::{Instant, sleep, timeout, timeout_at};

use super::sigv4::hex;
use super::{Bucket, BucketError, Condition, Key, List, ListPage, Put};

/// How long one attempt may take.
const TIMEOUT: Duration = Duration::from_secs(10);
/// The longest one operation may take, its retries and, for a conditional
/// write, its read back included: inside the 30 s a call has, so that the
/// caller learns that the bucket did not answer.
const OPERATION: Duration = Duration::from_secs(25);
/// What of [`OPERATION`] a conditional write leaves for its read back.
const READ_BACK: Duration = Duration::from_secs(8);
/// The waits before the second and third attempts.
const BACKOFF: [Duration; 2] = [Duration::from_millis(100), Duration::from_millis(400)];
/// How many times [`Client::put_own`] writes a key that is refused and then
/// found empty, before it gives up.
const PUT_OWN_ROUNDS: usize = 3;
/// Requests in flight at once, per replica (ADR 0129 decision 13), besides
/// the fence's two.
const IN_FLIGHT: usize = 64;

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct AttemptLabels {
    op: &'static str,
    outcome: &'static str,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct OpLabels {
    op: &'static str,
}

/// `reef_store_bucket_requests_total` and `reef_store_bucket_seconds`, both
/// counted per attempt.
#[derive(Clone, Debug)]
pub struct BucketMetrics {
    requests: Family<AttemptLabels, Counter>,
    seconds: Family<OpLabels, Histogram>,
}

impl BucketMetrics {
    /// The metrics, registered in `registry`.
    pub fn register(registry: &mut Registry) -> Self {
        let requests = Family::<AttemptLabels, Counter>::default();
        // 1 ms to 10 s, the range of the RPC histogram.
        let seconds = Family::<OpLabels, Histogram>::new_with_constructor(|| {
            Histogram::new([
                0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
            ])
        });
        registry.register(
            "reef_store_bucket_requests",
            "Attempts at bucket requests",
            requests.clone(),
        );
        registry.register(
            "reef_store_bucket_seconds",
            "How long an attempt at a bucket request took",
            seconds.clone(),
        );
        Self { requests, seconds }
    }
}

/// What [`Client::put_own`] found at the key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Owned {
    /// The key holds the caller's write.
    Landed {
        /// Its `ETag`.
        etag: String,
    },
    /// Another writer's object holds the key. The caller's write may still
    /// have been applied first, and then replaced by this one.
    Lost {
        /// Its body.
        body: Bytes,
        /// Its `ETag`.
        etag: String,
    },
}

/// Which of the client's requests in flight one counts as.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Slot {
    /// One of the replica's 64.
    #[default]
    Shared,
    /// One of the ownership record's two, so that the fence never queues behind
    /// them, nor a renewal behind a beat's PUT: every replica's lease waits on
    /// its GET.
    Fence,
}

/// How one request is attempted, where the client's own policy does not fit.
#[derive(Clone, Copy)]
pub struct Attempts<'a> {
    /// How long one attempt may take.
    pub timeout: Duration,
    /// How many more attempts follow a transient failure, at most two.
    pub retries: usize,
    /// Asked before each PUT attempt. A PUT it refuses is not sent, and
    /// answers [`BucketError::Withheld`].
    pub may_write: &'a (dyn Fn() -> bool + Send + Sync),
    /// Where each attempt waits to be sent.
    pub slot: Slot,
}

impl Default for Attempts<'_> {
    fn default() -> Self {
        Self {
            timeout: TIMEOUT,
            retries: BACKOFF.len(),
            may_write: &|| true,
            slot: Slot::Shared,
        }
    }
}

/// Why a bucket cannot be used by the store.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ProbeError {
    /// A conditional PUT was applied when its condition did not hold, or
    /// refused when it did.
    #[error("the bucket does not honour If-None-Match and If-Match on PutObject")]
    NoConditionalWrites,
    /// A GET answered with an object that a PUT had replaced.
    #[error("the bucket, or a cache before it, answers a GET with a replaced object")]
    StaleRead,
    /// A listing left out a key written before it.
    #[error("the bucket's listing does not show a key that was just written")]
    StaleListing,
    /// A probe request failed.
    #[error(transparent)]
    Bucket(#[from] BucketError),
}

impl Classify for ProbeError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::NoConditionalWrites | Self::StaleRead | Self::StaleListing => {
                ErrorKind::Unsupported
            }
            Self::Bucket(error) => error.kind(),
        }
    }
}

/// A [`Bucket`] with a 10 s timeout per attempt, two retries of a transient
/// failure (and of a 409 to a conditional write), 25 s for an operation in all,
/// at most 64 requests in flight and two of the fence's, and metrics.
pub struct Client {
    bucket: Arc<dyn Bucket>,
    in_flight: Semaphore,
    fence: Semaphore,
    metrics: BucketMetrics,
}

impl Client {
    /// The client of `bucket`.
    pub fn new(bucket: Arc<dyn Bucket>, metrics: BucketMetrics) -> Self {
        Self {
            bucket,
            in_flight: Semaphore::new(IN_FLIGHT),
            fence: Semaphore::new(2),
            metrics,
        }
    }

    /// [`Bucket::put`]. An error leaves the write unknown: after a timeout, a
    /// lost connection or a 5xx it may have been applied, or may yet be. And
    /// after a retry, [`Put::PreconditionFailed`] may be the answer to this
    /// call's own earlier attempt. A writer that must know uses
    /// [`Client::put_own`].
    pub async fn put(
        &self,
        key: &Key,
        bytes: Bytes,
        condition: Condition,
    ) -> Result<Put, BucketError> {
        let until = Instant::now() + OPERATION;
        self.put_with(key, bytes, condition, Attempts::default(), until)
            .await
    }

    /// [`Client::put`] under `attempts`.
    pub async fn put_under(
        &self,
        key: &Key,
        bytes: Bytes,
        condition: Condition,
        attempts: Attempts<'_>,
    ) -> Result<Put, BucketError> {
        let until = Instant::now() + OPERATION;
        self.put_with(key, bytes, condition, attempts, until).await
    }

    /// [`Client::put`] in one attempt, for a writer that tries again itself
    /// and says in its own words what failed.
    pub(crate) async fn put_once(
        &self,
        key: &Key,
        bytes: Bytes,
        condition: Condition,
    ) -> Result<Put, BucketError> {
        let attempts = Attempts {
            retries: 0,
            ..Attempts::default()
        };
        self.put_under(key, bytes, condition, attempts).await
    }

    async fn put_with(
        &self,
        key: &Key,
        bytes: Bytes,
        condition: Condition,
        attempts: Attempts<'_>,
        until: Instant,
    ) -> Result<Put, BucketError> {
        let conditional = condition != Condition::None;
        self.request(
            "put",
            conditional,
            attempts,
            until,
            attempts.may_write,
            || self.bucket.put(key, bytes.clone(), condition.clone()),
            |answer| match answer {
                Put::Created { .. } => "ok",
                Put::PreconditionFailed => "precondition_failed",
            },
        )
        .await
    }

    /// A conditional PUT by a writer that can tell its own object from
    /// another's, which an `ETag` alone cannot. A refusal or an error is
    /// followed by a GET, and `is_mine` judges the body found there, so a write
    /// that landed and whose answer was lost counts as written. Unless another
    /// writer has replaced it by then: that reads as [`Owned::Lost`].
    ///
    /// An error is returned when that GET cannot settle what happened, and then
    /// the write may have been applied, or may yet be.
    ///
    /// With the bucket down this takes 25 s: the PUT's attempts, then the
    /// GET's in what they leave. A caller with a shorter deadline drops the
    /// future, which leaves the write unknown.
    pub async fn put_own(
        &self,
        key: &Key,
        bytes: Bytes,
        condition: Condition,
        is_mine: impl Fn(&[u8]) -> bool + Send,
    ) -> Result<Owned, BucketError> {
        self.put_own_with(key, bytes, condition, is_mine, Attempts::default())
            .await
    }

    /// [`Client::put_own`] under `attempts`, which its GET follows too.
    pub async fn put_own_with(
        &self,
        key: &Key,
        bytes: Bytes,
        condition: Condition,
        is_mine: impl Fn(&[u8]) -> bool + Send,
        attempts: Attempts<'_>,
    ) -> Result<Owned, BucketError> {
        let until = Instant::now() + OPERATION;
        // A key deleted between the refusal and the GET is written again.
        for _ in 0..PUT_OWN_ROUNDS {
            match self
                .put_with(
                    key,
                    bytes.clone(),
                    condition.clone(),
                    attempts,
                    until - READ_BACK,
                )
                .await
            {
                Ok(Put::Created { etag }) => return Ok(Owned::Landed { etag }),
                Ok(Put::PreconditionFailed) => {
                    if let Some((body, etag)) = self.get_until(key, None, attempts, until).await? {
                        return Ok(if is_mine(&body) {
                            Owned::Landed { etag }
                        } else {
                            Owned::Lost { body, etag }
                        });
                    }
                }
                // Whatever the last attempt answered, an earlier one may have
                // landed. With nothing there, the object to be replaced still
                // there, or no answer, the write may yet land.
                Err(error) => {
                    return match self.get_until(key, None, attempts, until).await {
                        Ok(Some((body, etag))) if is_mine(&body) => Ok(Owned::Landed { etag }),
                        Ok(Some((body, etag))) if condition.rules_out(&etag) => {
                            Ok(Owned::Lost { body, etag })
                        }
                        _ => Err(error),
                    };
                }
            }
        }
        Err(BucketError::Vanished)
    }

    /// [`Bucket::get`].
    pub async fn get(
        &self,
        key: &Key,
        range: Option<Range<u64>>,
    ) -> Result<Option<(Bytes, String)>, BucketError> {
        self.get_with(key, range, Attempts::default()).await
    }

    /// [`Client::get`] under `attempts`.
    pub async fn get_with(
        &self,
        key: &Key,
        range: Option<Range<u64>>,
        attempts: Attempts<'_>,
    ) -> Result<Option<(Bytes, String)>, BucketError> {
        let until = Instant::now() + OPERATION;
        self.get_until(key, range, attempts, until).await
    }

    async fn get_until(
        &self,
        key: &Key,
        range: Option<Range<u64>>,
        attempts: Attempts<'_>,
        until: Instant,
    ) -> Result<Option<(Bytes, String)>, BucketError> {
        self.request(
            "get",
            false,
            attempts,
            until,
            &|| true,
            || self.bucket.get(key, range.clone()),
            |_| "ok",
        )
        .await
    }

    /// [`Bucket::head`].
    pub async fn head(&self, key: &Key) -> Result<Option<u64>, BucketError> {
        self.request(
            "head",
            false,
            Attempts::default(),
            Instant::now() + OPERATION,
            &|| true,
            || self.bucket.head(key),
            |_| "ok",
        )
        .await
    }

    /// [`Bucket::delete`].
    pub async fn delete(&self, key: &Key) -> Result<(), BucketError> {
        self.request(
            "delete",
            false,
            Attempts::default(),
            Instant::now() + OPERATION,
            &|| true,
            || self.bucket.delete(key),
            |()| "ok",
        )
        .await
    }

    /// [`Bucket::list`].
    pub async fn list(&self, request: &List<'_>) -> Result<ListPage, BucketError> {
        self.request(
            "list",
            false,
            Attempts::default(),
            Instant::now() + OPERATION,
            &|| true,
            || self.bucket.list(request),
            |_| "ok",
        )
        .await
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "each is one part of what one operation's request is"
    )]
    async fn request<T, F>(
        &self,
        op: &'static str,
        conditional: bool,
        attempts: Attempts<'_>,
        until: Instant,
        may_send: &(dyn Fn() -> bool + Send + Sync),
        attempt: impl Fn() -> F,
        outcome_of: fn(&T) -> &'static str,
    ) -> Result<T, BucketError>
    where
        F: Future<Output = Result<T, BucketError>>,
    {
        let mut waits = BACKOFF.iter().take(attempts.retries);
        loop {
            // Held for the attempt only, so a waiting retry blocks no one.
            let result = {
                let slots = match attempts.slot {
                    Slot::Shared => &self.in_flight,
                    Slot::Fence => &self.fence,
                };
                let Ok(_permit) = timeout_at(until, slots.acquire()).await else {
                    return Err(BucketError::Timeout(OPERATION));
                };
                // Asked with the permit held: the wait for one can be long.
                if !may_send() {
                    return Err(BucketError::Withheld);
                }
                let started = Instant::now();
                let limit = attempts.timeout.min(until.duration_since(started));
                let result = timeout(limit, attempt())
                    .await
                    .unwrap_or(Err(BucketError::Timeout(limit)));
                let outcome = match &result {
                    Ok(answer) => outcome_of(answer),
                    Err(BucketError::Conflict) => "conflict",
                    Err(BucketError::Timeout(_)) => "timeout",
                    Err(_) => "error",
                };
                self.metrics
                    .requests
                    .get_or_create(&AttemptLabels { op, outcome })
                    .inc();
                self.metrics
                    .seconds
                    .get_or_create(&OpLabels { op })
                    .observe(started.elapsed().as_secs_f64());
                result
            };
            let error = match result {
                Ok(answer) => return Ok(answer),
                Err(error) => error,
            };
            let retry =
                error.is_transient() || (conditional && matches!(error, BucketError::Conflict));
            match waits.next() {
                Some(wait) if retry && Instant::now() + *wait < until => {
                    tracing::warn!(method = op, error = %error, "bucket request failed; retrying");
                    sleep(*wait).await;
                }
                _ => return Err(error),
            }
        }
    }

    /// Checks that the bucket applies `If-None-Match: *` and `If-Match`,
    /// without which two writers could both win a key, and that a GET after a
    /// PUT returns what it wrote, without which a replaced ownership record
    /// would still give a lease. Writes one key under `{prefix}meta/probe/`,
    /// named at random so replicas starting together do not meet, and removes
    /// it.
    pub async fn probe_conditional_writes(&self, prefix: &str) -> Result<(), ProbeError> {
        let key = probe_key(prefix)?;
        let probed = self.probe_conditions(&key).await;
        let removed = self.delete(&key).await;
        probed?;
        Ok(removed?)
    }

    async fn probe_conditions(&self, key: &Key) -> Result<(), ProbeError> {
        let (first, second) = (Bytes::from_static(b"first"), Bytes::from_static(b"second"));
        // A server without the headers may say so rather than ignore them.
        let unsupported = |error: BucketError| match error {
            BucketError::Status { status: 501, .. } => ProbeError::NoConditionalWrites,
            error => error.into(),
        };
        let created = self
            .put_own(key, first.clone(), Condition::IfNoneMatch, |body| {
                body == b"first"
            })
            .await
            .map_err(unsupported)?;
        let Owned::Landed { etag } = created else {
            return Err(ProbeError::NoConditionalWrites);
        };
        // Read before it is replaced, so that a cache holds it.
        self.get(key, None).await?;
        for condition in [
            Condition::IfNoneMatch,
            Condition::IfMatch("\"00000000000000000000000000000000\"".to_owned()),
        ] {
            let refused = self
                .put(key, second.clone(), condition)
                .await
                .map_err(unsupported)?;
            if refused != Put::PreconditionFailed {
                return Err(ProbeError::NoConditionalWrites);
            }
        }
        let replaced = self
            .put_own(key, second, Condition::IfMatch(etag), |body| {
                body == b"second"
            })
            .await
            .map_err(unsupported)?;
        if matches!(replaced, Owned::Lost { .. }) {
            return Err(ProbeError::NoConditionalWrites);
        }
        match self.get(key, None).await? {
            Some((body, _)) if body == b"second"[..] => Ok(()),
            _ => Err(ProbeError::StaleRead),
        }
    }

    /// Checks that a listing shows a key written just before it, which the
    /// sweeps that compare the bucket with the database rely on.
    pub async fn probe_listing(&self, prefix: &str) -> Result<(), ProbeError> {
        let key = probe_key(prefix)?;
        self.put(&key, Bytes::from_static(b"probe"), Condition::None)
            .await?;
        let listed = self
            .list(&List {
                prefix: key.as_str(),
                delimiter: None,
                start_after: None,
                max_keys: 1,
                continuation: None,
            })
            .await;
        let removed = self.delete(&key).await;
        let found = listed?.keys.iter().any(|(name, _)| name == key.as_str());
        removed?;
        if found {
            Ok(())
        } else {
            Err(ProbeError::StaleListing)
        }
    }
}

fn probe_key(prefix: &str) -> Result<Key, BucketError> {
    let mut random = [0_u8; 16];
    ring::rand::SystemRandom::new()
        .fill(&mut random)
        .map_err(|_| BucketError::Setup("the system's random source failed".to_owned()))?;
    Key::new(format!("{prefix}meta/probe/{}", hex(&random)))
        .ok_or_else(|| BucketError::Setup(format!("no key can start with {prefix:?}")))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::bucket::fault::{FailPoint, FaultBucket, KeyMatch};
    use crate::bucket::fs::FsBucket;
    use crate::bucket::s3::tests::{FakeS3, Reply};
    use crate::service::DEADLINE;

    struct Rig {
        client: Client,
        faults: Arc<FaultBucket>,
        registry: Registry,
        _dir: tempfile::TempDir,
    }

    fn rig() -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let faults = Arc::new(FaultBucket::new(Arc::new(FsBucket::new(dir.path()))));
        let mut registry = Registry::default();
        let client = Client::new(faults.clone(), BucketMetrics::register(&mut registry));
        Rig {
            client,
            faults,
            registry,
            _dir: dir,
        }
    }

    fn attempts(registry: &Registry, op: &str, outcome: &str) -> u64 {
        let mut text = String::new();
        prometheus_client::encoding::text::encode(&mut text, registry).unwrap();
        let line =
            format!("reef_store_bucket_requests_total{{op=\"{op}\",outcome=\"{outcome}\"}} ");
        text.lines()
            .find_map(|l| l.strip_prefix(&line))
            .map_or(0, |n| n.parse().unwrap())
    }

    fn body(text: &'static str) -> Bytes {
        Bytes::from_static(text.as_bytes())
    }

    /// Never answers.
    struct Silent;

    #[async_trait::async_trait]
    impl Bucket for Silent {
        async fn put(&self, _: &Key, _: Bytes, _: Condition) -> Result<Put, BucketError> {
            std::future::pending().await
        }

        async fn get(
            &self,
            _: &Key,
            _: Option<Range<u64>>,
        ) -> Result<Option<(Bytes, String)>, BucketError> {
            std::future::pending().await
        }

        async fn head(&self, _: &Key) -> Result<Option<u64>, BucketError> {
            std::future::pending().await
        }

        async fn delete(&self, _: &Key) -> Result<(), BucketError> {
            std::future::pending().await
        }

        async fn list(&self, _: &List<'_>) -> Result<ListPage, BucketError> {
            std::future::pending().await
        }
    }

    /// A stopped bucket is given up while the call that asked can still say
    /// so: a read, and a conditional write with its read back.
    #[tokio::test(start_paused = true)]
    async fn a_silent_bucket_is_given_up_inside_a_call() {
        let mut registry = Registry::default();
        let client = Client::new(Arc::new(Silent), BucketMetrics::register(&mut registry));
        let key = Key::new("k").unwrap();

        let started = Instant::now();
        client.get(&key, None).await.unwrap_err();
        let read = started.elapsed();
        let started = Instant::now();
        client
            .put_own(&key, body("x"), Condition::IfNoneMatch, |_| true)
            .await
            .unwrap_err();
        let write = started.elapsed();

        assert!(read < DEADLINE, "a read takes {read:?}");
        assert!(write < DEADLINE, "a write takes {write:?}");
    }

    #[tokio::test]
    async fn a_409_to_a_conditional_write_is_retried() {
        let fake = FakeS3::start(vec![Reply::status(409), Reply::status(200)]).await;
        let mut registry = Registry::default();
        let client = Client::new(
            Arc::new(fake.bucket()),
            BucketMetrics::register(&mut registry),
        );

        let put = client
            .put(&Key::new("k").unwrap(), body("x"), Condition::IfNoneMatch)
            .await
            .unwrap();

        assert!(matches!(put, Put::Created { .. }), "{put:?}");
        assert_eq!(fake.requests(), 2);
        assert_eq!(attempts(&registry, "put", "conflict"), 1);
        assert_eq!(attempts(&registry, "put", "ok"), 1);
    }

    #[tokio::test]
    async fn a_500_or_503_is_retried_twice_and_then_returned() {
        let fake = FakeS3::start(vec![
            Reply::status(500),
            Reply::status(503),
            Reply::status(503),
            Reply::status(200),
        ])
        .await;
        let mut registry = Registry::default();
        let client = Client::new(
            Arc::new(fake.bucket()),
            BucketMetrics::register(&mut registry),
        );

        let error = client.head(&Key::new("k").unwrap()).await.unwrap_err();

        assert!(
            matches!(error, BucketError::Status { status: 503, .. }),
            "{error:?}"
        );
        assert_eq!(fake.requests(), 3);
    }

    #[tokio::test]
    async fn a_refusal_is_not_retried() {
        let fake = FakeS3::start(vec![Reply::status(403), Reply::status(200)]).await;
        let mut registry = Registry::default();
        let client = Client::new(
            Arc::new(fake.bucket()),
            BucketMetrics::register(&mut registry),
        );

        let error = client.delete(&Key::new("k").unwrap()).await.unwrap_err();

        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
        assert_eq!(fake.requests(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_attempt_times_out_after_10_s_and_is_retried() {
        let rig = rig();
        rig.faults
            .fail(KeyMatch::Any, FailPoint::Stall(Duration::from_secs(60)));
        let started = Instant::now();

        rig.client.head(&Key::new("k").unwrap()).await.unwrap();

        assert_eq!(started.elapsed(), TIMEOUT + BACKOFF[0]);
        assert_eq!(attempts(&rig.registry, "head", "timeout"), 1);
        assert_eq!(attempts(&rig.registry, "head", "ok"), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn at_most_64_requests_are_in_flight() {
        struct Gauge {
            now: AtomicUsize,
            most: AtomicUsize,
        }
        #[async_trait::async_trait]
        impl Bucket for Gauge {
            async fn put(&self, _: &Key, _: Bytes, _: Condition) -> Result<Put, BucketError> {
                unreachable!("only HEAD is sent")
            }
            async fn get(
                &self,
                _: &Key,
                _: Option<Range<u64>>,
            ) -> Result<Option<(Bytes, String)>, BucketError> {
                unreachable!("only HEAD is sent")
            }
            async fn head(&self, _: &Key) -> Result<Option<u64>, BucketError> {
                let now = self.now.fetch_add(1, Ordering::SeqCst) + 1;
                self.most.fetch_max(now, Ordering::SeqCst);
                sleep(Duration::from_secs(1)).await;
                self.now.fetch_sub(1, Ordering::SeqCst);
                Ok(None)
            }
            async fn delete(&self, _: &Key) -> Result<(), BucketError> {
                unreachable!("only HEAD is sent")
            }
            async fn list(&self, _: &List<'_>) -> Result<ListPage, BucketError> {
                unreachable!("only HEAD is sent")
            }
        }
        let gauge = Arc::new(Gauge {
            now: AtomicUsize::new(0),
            most: AtomicUsize::new(0),
        });
        let client = Arc::new(Client::new(
            gauge.clone(),
            BucketMetrics::register(&mut Registry::default()),
        ));

        let mut calls = tokio::task::JoinSet::new();
        for _ in 0..100 {
            let client = client.clone();
            calls.spawn(async move { client.head(&Key::new("k").unwrap()).await.unwrap() });
        }
        calls.join_all().await;

        assert_eq!(gauge.most.load(Ordering::SeqCst), IN_FLIGHT);
    }

    #[tokio::test]
    async fn a_put_whose_answer_was_lost_is_recognized_as_its_own() {
        let rig = rig();
        let key = Key::new("meta/owner").unwrap();
        rig.faults.fail(KeyMatch::Meta, FailPoint::PutAfter);

        let owned = rig
            .client
            .put_own(&key, body("mine"), Condition::IfNoneMatch, |b| b == b"mine")
            .await
            .unwrap();

        assert!(matches!(owned, Owned::Landed { .. }), "{owned:?}");
        assert_eq!(attempts(&rig.registry, "put", "error"), 1);
        assert_eq!(attempts(&rig.registry, "put", "precondition_failed"), 1);
    }

    #[tokio::test]
    async fn another_writers_object_is_a_loss() {
        let rig = rig();
        let key = Key::new("k").unwrap();
        rig.client
            .put(&key, body("theirs"), Condition::None)
            .await
            .unwrap();

        let owned = rig
            .client
            .put_own(&key, body("mine"), Condition::IfNoneMatch, |b| b == b"mine")
            .await
            .unwrap();

        match owned {
            Owned::Lost { body: found, .. } => assert_eq!(found, body("theirs")),
            landed @ Owned::Landed { .. } => panic!("{landed:?}"),
        }
    }

    #[tokio::test]
    async fn a_refused_write_of_a_key_that_holds_nothing_gives_up() {
        let rig = rig();
        let stale = Condition::IfMatch("\"gone\"".to_owned());

        let error = rig
            .client
            .put_own(&Key::new("k").unwrap(), body("mine"), stale, |_| true)
            .await
            .unwrap_err();

        assert!(matches!(error, BucketError::Vanished), "{error:?}");
        assert_eq!(attempts(&rig.registry, "put", "precondition_failed"), 3);
    }

    /// An [`FsBucket`] whose PUTs end in `error`, after the write when
    /// `lands`.
    struct Unanswered {
        inner: FsBucket,
        lands: bool,
        reads: bool,
        error: fn() -> BucketError,
    }

    #[async_trait::async_trait]
    impl Bucket for Unanswered {
        async fn put(
            &self,
            key: &Key,
            bytes: Bytes,
            condition: Condition,
        ) -> Result<Put, BucketError> {
            if self.lands {
                self.inner.put(key, bytes, condition).await?;
            }
            Err((self.error)())
        }
        async fn get(
            &self,
            key: &Key,
            range: Option<Range<u64>>,
        ) -> Result<Option<(Bytes, String)>, BucketError> {
            if self.reads {
                self.inner.get(key, range).await
            } else {
                Err(BucketError::Transport("the read failed too".to_owned()))
            }
        }
        async fn head(&self, key: &Key) -> Result<Option<u64>, BucketError> {
            self.inner.head(key).await
        }
        async fn delete(&self, key: &Key) -> Result<(), BucketError> {
            self.inner.delete(key).await
        }
        async fn list(&self, request: &List<'_>) -> Result<ListPage, BucketError> {
            self.inner.list(request).await
        }
    }

    fn status(status: u16) -> BucketError {
        BucketError::Status {
            status,
            code: String::new(),
            message: String::new(),
        }
    }

    /// Ways a write can end that do not say whether it was applied.
    const UNKNOWN: [fn() -> BucketError; 5] = [
        || BucketError::Timeout(TIMEOUT),
        || status(502),
        || status(503),
        || BucketError::Malformed("no ETag".to_owned()),
        || BucketError::Conflict,
    ];

    /// `put_own` of `mine` over a key that holds `held`, and the condition on
    /// the object held, through an [`Unanswered`] bucket.
    async fn put_over(
        held: Option<&'static str>,
        replace: bool,
        lands: bool,
        reads: bool,
        error: fn() -> BucketError,
    ) -> Result<Owned, BucketError> {
        let dir = tempfile::tempdir().unwrap();
        let inner = FsBucket::new(dir.path());
        let key = Key::new("meta/owner").unwrap();
        let mut condition = Condition::IfNoneMatch;
        if let Some(held) = held {
            let put = inner.put(&key, body(held), Condition::None).await.unwrap();
            if let (true, Put::Created { etag }) = (replace, put) {
                condition = Condition::IfMatch(etag);
            }
        }
        let bucket = Arc::new(Unanswered {
            inner,
            lands,
            reads,
            error,
        });
        let metrics = BucketMetrics::register(&mut Registry::default());
        Client::new(bucket, metrics)
            .put_own(&key, body("mine"), condition, |b| b == b"mine")
            .await
    }

    #[tokio::test(start_paused = true)]
    async fn a_write_that_ends_unknown_is_read_back() {
        for error in UNKNOWN {
            let ending = error().to_string();
            for (held, replace) in [(None, false), (Some("old"), true)] {
                let owned = put_over(held, replace, true, true, error).await;
                assert!(
                    matches!(owned, Ok(Owned::Landed { .. })),
                    "{ending}, over {held:?}: {owned:?}"
                );
            }
            // Another writer's object, which this write can no longer replace.
            let owned = put_over(Some("theirs"), false, false, true, error).await;
            assert!(
                matches!(&owned, Ok(Owned::Lost { body, .. }) if body == "theirs"),
                "{ending}: {owned:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_back_that_settles_nothing_returns_the_first_error() {
        for error in UNKNOWN {
            let first = error().to_string();
            for (held, replace, reads) in [
                // Nothing there, and the write may still be on its way.
                (None, false, true),
                // The object to be replaced is still there, likewise.
                (Some("old"), true, true),
                (None, false, false),
            ] {
                let owned = put_over(held, replace, false, reads, error).await;
                assert_eq!(owned.unwrap_err().to_string(), first, "over {held:?}");
            }
        }
        // A refusal of the write is read back too, and returned when the key
        // shows nothing of it.
        let owned = put_over(None, false, false, true, || status(403)).await;
        assert_eq!(owned.unwrap_err().kind(), ErrorKind::PermissionDenied);
    }

    #[tokio::test]
    async fn a_write_answered_without_an_etag_is_read_back() {
        let fake = FakeS3::raw(vec![
            "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            "HTTP/1.1 200 OK\r\nETag: \"e\"\r\nContent-Length: 4\r\nConnection: close\r\n\r\nmine",
        ])
        .await;
        let metrics = BucketMetrics::register(&mut Registry::default());
        let client = Client::new(Arc::new(fake.bucket()), metrics);

        let owned = client
            .put_own(
                &Key::new("k").unwrap(),
                body("mine"),
                Condition::IfNoneMatch,
                |b| b == b"mine",
            )
            .await;

        assert!(
            matches!(&owned, Ok(Owned::Landed { etag }) if etag == "\"e\""),
            "{owned:?}"
        );
    }

    #[tokio::test]
    async fn the_object_to_be_replaced_is_known_however_its_etag_is_written() {
        const LOST_ANSWER: &str = "HTTP/1.1 504 \r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        for read in [
            "HTTP/1.1 200 OK\r\nETag: W/\"old\"\r\nContent-Length: 3\r\nConnection: close\r\n\r\nold",
            "HTTP/1.1 200 OK\r\nETag: old\r\nContent-Length: 3\r\nConnection: close\r\n\r\nold",
        ] {
            let fake = FakeS3::raw(vec![LOST_ANSWER, read]).await;
            let metrics = BucketMetrics::register(&mut Registry::default());
            let client = Client::new(Arc::new(fake.bucket()), metrics);

            let owned = client
                .put_own(
                    &Key::new("k").unwrap(),
                    body("mine"),
                    Condition::IfMatch("\"old\"".to_owned()),
                    |b| b == b"mine",
                )
                .await;

            assert!(
                matches!(owned, Err(BucketError::Status { status: 504, .. })),
                "{read:?} gave {owned:?}"
            );
        }
    }

    async fn probe_keys(client: &Client) -> usize {
        client
            .list(&List {
                prefix: "p/",
                delimiter: None,
                start_after: None,
                max_keys: 1000,
                continuation: None,
            })
            .await
            .unwrap()
            .keys
            .len()
    }

    #[tokio::test]
    async fn the_probes_accept_a_conforming_bucket_and_leave_nothing() {
        let rig = rig();
        rig.client.probe_conditional_writes("p/").await.unwrap();
        rig.client.probe_listing("p/").await.unwrap();
        assert_eq!(probe_keys(&rig.client).await, 0);
    }

    #[tokio::test]
    async fn a_bucket_that_ignores_conditions_fails_the_probe() {
        let rig = rig();
        rig.faults.fail(KeyMatch::Any, FailPoint::NoConditional);

        let error = rig.client.probe_conditional_writes("p/").await.unwrap_err();

        assert!(
            matches!(error, ProbeError::NoConditionalWrites),
            "{error:?}"
        );
        assert_eq!(probe_keys(&rig.client).await, 0);
    }

    #[tokio::test]
    async fn a_stale_listing_fails_the_probe() {
        let rig = rig();
        rig.faults.fail(KeyMatch::Meta, FailPoint::ListStale);

        let error = rig.client.probe_listing("p/").await.unwrap_err();

        assert!(matches!(error, ProbeError::StaleListing), "{error:?}");
        assert_eq!(probe_keys(&rig.client).await, 0);
    }
}
