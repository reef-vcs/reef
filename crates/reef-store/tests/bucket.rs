//! The bucket client against a real S3 server. The five-operation checks also
//! run against `FsBucket`, so that the double the other tests use answers as a
//! server does.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    reason = "test helpers outside #[test] fns: a panic is the failure report, and a skip is said on stdout"
)]

mod support;

use std::collections::HashMap;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use hyper::body::Bytes;
use prometheus_client::registry::Registry;
use reef_store::bucket::fault::{FailPoint, FaultBucket, KeyMatch};
use reef_store::bucket::fs::FsBucket;
use reef_store::bucket::{
    Attempts, Bucket, BucketError, BucketMetrics, Client, Condition, Key, List, ListPage, Owned,
    ProbeError, Put, S3Bucket, Slot,
};
use ring::rand::SecureRandom as _;
use support::TestServices;
use tokio::sync::Barrier;
use tokio::time::sleep;

fn client(bucket: Arc<dyn Bucket>) -> Client {
    Client::new(bucket, BucketMetrics::register(&mut Registry::default()))
}

/// A prefix no other test or run uses.
fn prefix() -> String {
    let mut random = [0_u8; 8];
    ring::rand::SystemRandom::new().fill(&mut random).unwrap();
    format!("t/{:016x}/", u64::from_be_bytes(random))
}

fn body(text: &str) -> Bytes {
    Bytes::copy_from_slice(text.as_bytes())
}

/// The client of the test server, with the directory its credentials are in.
fn service(services: &TestServices) -> (Arc<S3Bucket>, Client, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let s3 = Arc::new(S3Bucket::new(&services.bucket_config(dir.path())).unwrap());
    (s3.clone(), client(s3), dir)
}

async fn create(client: &Client, key: &Key, text: &str) -> String {
    match client
        .put(key, body(text), Condition::IfNoneMatch)
        .await
        .unwrap()
    {
        Put::Created { etag } => etag,
        Put::PreconditionFailed => panic!("{} already exists", key.as_str()),
    }
}

fn names(page: &ListPage) -> Vec<&str> {
    page.keys.iter().map(|(key, _)| key.as_str()).collect()
}

async fn five_operations(client: &Client) {
    let prefix = prefix();
    let key = |name: &str| Key::new(format!("{prefix}{name}")).unwrap();

    // PUT and GET, whole and in ranges. The odd name has to survive the path
    // encoding and the signature.
    let odd = key("odd name+=&%~é");
    create(client, &odd, "0123456789").await;
    let (bytes, _) = client.get(&odd, None).await.unwrap().unwrap();
    assert_eq!(bytes, body("0123456789"));
    for (range, expected) in [(0..1, "0"), (3..7, "3456"), (8..20, "89")] {
        let (bytes, _) = client
            .get(&odd, Some(range.clone()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bytes, body(expected), "{range:?}");
    }
    assert!(client.get(&odd, Some(10..11)).await.is_err());

    assert_eq!(client.head(&odd).await.unwrap(), Some(10));

    let missing = key("missing");
    assert_eq!(client.get(&missing, None).await.unwrap(), None);
    assert_eq!(client.get(&missing, Some(0..1)).await.unwrap(), None);
    assert_eq!(client.head(&missing).await.unwrap(), None);
    client.delete(&missing).await.unwrap();

    client.delete(&odd).await.unwrap();
    client.delete(&odd).await.unwrap();
    assert_eq!(client.head(&odd).await.unwrap(), None);

    for name in ["r/a/1", "r/a/2", "r/b/1", "r/c", "r/d/1", "s"] {
        create(client, &key(name), "x").await;
    }
    let r = format!("{prefix}r/");
    let full = |names: &[&str]| -> Vec<String> {
        names.iter().map(|name| format!("{prefix}{name}")).collect()
    };
    let request = List {
        prefix: &r,
        delimiter: None,
        start_after: None,
        max_keys: 1000,
        continuation: None,
    };
    let all = client.list(&request).await.unwrap();
    assert_eq!(
        names(&all),
        full(&["r/a/1", "r/a/2", "r/b/1", "r/c", "r/d/1"])
    );
    assert_eq!(all.next, None);
    let age = all.keys[0].1.elapsed().unwrap_or_default();
    assert!(age.as_secs() < 3600, "written {age:?} ago");

    let grouped = client
        .list(&List {
            delimiter: Some('/'),
            ..request
        })
        .await
        .unwrap();
    assert_eq!(names(&grouped), full(&["r/c"]));
    assert_eq!(grouped.prefixes, full(&["r/a/", "r/b/", "r/d/"]));

    let after = format!("{prefix}r/a/2");
    let later = client
        .list(&List {
            start_after: Some(&after),
            ..request
        })
        .await
        .unwrap();
    assert_eq!(names(&later), full(&["r/b/1", "r/c", "r/d/1"]));

    // Pages of two, with and without the delimiter, lose and repeat nothing.
    for delimiter in [None, Some('/')] {
        let (mut keys, mut prefixes) = (Vec::new(), Vec::new());
        let mut continuation: Option<String> = None;
        loop {
            let page = client
                .list(&List {
                    delimiter,
                    max_keys: 2,
                    continuation: continuation.as_deref(),
                    ..request
                })
                .await
                .unwrap();
            assert!(page.keys.len() + page.prefixes.len() <= 2);
            keys.extend(page.keys.into_iter().map(|(key, _)| key));
            prefixes.extend(page.prefixes);
            continuation = page.next;
            if continuation.is_none() {
                break;
            }
        }
        if delimiter.is_none() {
            assert_eq!(keys, names(&all));
            assert_eq!(prefixes, Vec::<String>::new());
        } else {
            assert_eq!(keys, names(&grouped));
            assert_eq!(prefixes, grouped.prefixes);
        }
    }

    for name in ["r/a/1", "r/a/2", "r/b/1", "r/c", "r/d/1", "s"] {
        client.delete(&key(name)).await.unwrap();
    }
}

#[tokio::test]
async fn five_operations_against_the_filesystem() {
    let dir = tempfile::tempdir().unwrap();
    five_operations(&client(Arc::new(FsBucket::new(dir.path())))).await;
}

#[tokio::test]
async fn s3_five_operations_against_the_service() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let (_, client, _dir) = service(&services);
    five_operations(&client).await;
}

/// 16 writers put one key under `condition` at once. Returns the body of the
/// one that was told it wrote.
async fn race(client: &Arc<Client>, key: &Key, condition: &Condition) -> Bytes {
    const WRITERS: usize = 16;
    let start = Arc::new(Barrier::new(WRITERS));
    let mut writers = tokio::task::JoinSet::new();
    for writer in 0..WRITERS {
        let (client, key, condition) = (client.clone(), key.clone(), condition.clone());
        let start = start.clone();
        writers.spawn(async move {
            let mine = body(&format!("writer {writer} under {condition:?}"));
            start.wait().await;
            let put = client.put(&key, mine.clone(), condition).await.unwrap();
            matches!(put, Put::Created { .. }).then_some(mine)
        });
    }
    let mut winners: Vec<Bytes> = writers.join_all().await.into_iter().flatten().collect();
    assert_eq!(winners.len(), 1, "one winner under {condition:?}");
    winners.remove(0)
}

#[tokio::test(flavor = "multi_thread")]
async fn conditional_writes_against_the_service() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let (s3, client, _dir) = service(&services);
    let client = Arc::new(client);
    let prefix = prefix();
    let key = Key::new(format!("{prefix}meta/record")).unwrap();

    // If-None-Match: * writes once.
    let first = create(&client, &key, "first").await;
    let again = client
        .put(&key, body("again"), Condition::IfNoneMatch)
        .await
        .unwrap();
    assert_eq!(again, Put::PreconditionFailed);

    // If-Match writes over the ETag it names, and no other.
    let current = Condition::IfMatch(first);
    let replaced = client
        .put(&key, body("second"), current.clone())
        .await
        .unwrap();
    assert!(matches!(replaced, Put::Created { .. }), "{replaced:?}");
    let stale = client.put(&key, body("third"), current).await.unwrap();
    assert_eq!(stale, Put::PreconditionFailed);
    let (held, _) = client.get(&key, None).await.unwrap().unwrap();
    assert_eq!(held, body("second"));
    client.delete(&key).await.unwrap();
    let gone = client
        .put(&key, body("x"), Condition::IfMatch("\"gone\"".to_owned()))
        .await
        .unwrap();
    assert_eq!(gone, Put::PreconditionFailed);

    // Under a race, too: a server that judges each request alone would pass
    // everything above.
    for round in 0..8 {
        let key = Key::new(format!("{prefix}race/{round}")).unwrap();
        let won = race(&client, &key, &Condition::IfNoneMatch).await;
        let (held, etag) = client.get(&key, None).await.unwrap().unwrap();
        assert_eq!(held, won);
        let won = race(&client, &key, &Condition::IfMatch(etag)).await;
        let (held, _) = client.get(&key, None).await.unwrap().unwrap();
        assert_eq!(held, won);
        client.delete(&key).await.unwrap();
    }

    // A write that lands and loses its answer: the retry is refused, and the
    // GET that follows finds the writer's own `write_id`.
    let faults = Arc::new(FaultBucket::new(s3));
    let retrying = self::client(faults.clone());
    faults.fail(KeyMatch::Meta, FailPoint::PutAfter);
    let written = body("{\"write_id\":\"a1\"}");
    let owned = retrying
        .put_own(&key, written.clone(), Condition::IfNoneMatch, |held| {
            held == written
        })
        .await
        .unwrap();
    assert!(matches!(owned, Owned::Landed { .. }), "{owned:?}");
    client.delete(&key).await.unwrap();
}

/// A replica's lease can end while a PUT waits to be sent, whether for its
/// retry or for one of the slots that are in flight.
#[tokio::test]
async fn a_put_is_allowed_only_at_the_moment_each_attempt_is_sent() {
    let dir = tempfile::tempdir().unwrap();
    let faults = Arc::new(FaultBucket::new(Arc::new(FsBucket::new(dir.path()))));
    let client = client(faults.clone());
    let key = |name: &str| Key::new(name).unwrap();
    let put = async |name: &str, slot: Slot, may_write: &(dyn Fn() -> bool + Send + Sync)| {
        client
            .put_own_with(
                &key(name),
                body(name),
                Condition::IfNoneMatch,
                |_| false,
                Attempts {
                    may_write,
                    slot,
                    ..Attempts::default()
                },
            )
            .await
    };

    // The first attempt fails, and the lease has ended before the second.
    faults.fail(KeyMatch::Any, FailPoint::Put);
    let asked = AtomicUsize::new(0);
    let once = || asked.fetch_add(1, Ordering::SeqCst) == 0;
    let retried = put("retried", Slot::Shared, &once).await;
    assert!(matches!(retried, Err(BucketError::Withheld)), "{retried:?}");

    // Both of the fence's slots are taken, and the lease ends while the third
    // PUT waits for one.
    for _ in 0..2 {
        faults.fail(KeyMatch::Any, FailPoint::Stall(Duration::from_millis(500)));
    }
    let allowed = AtomicBool::new(true);
    let may_write = || allowed.load(Ordering::SeqCst);
    let always = || true;
    let (first, second, queued, ()) = tokio::join!(
        put("first", Slot::Fence, &always),
        put("second", Slot::Fence, &always),
        put("queued", Slot::Fence, &may_write),
        async {
            sleep(Duration::from_millis(100)).await;
            allowed.store(false, Ordering::SeqCst);
        }
    );
    first.unwrap();
    second.unwrap();
    assert!(matches!(queued, Err(BucketError::Withheld)), "{queued:?}");
    assert_eq!(client.head(&key("queued")).await.unwrap(), None);
}

#[tokio::test]
async fn the_probes_accept_the_service() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let (_, client, _dir) = service(&services);
    let prefix = prefix();
    client.probe_conditional_writes(&prefix).await.unwrap();
    client.probe_listing(&prefix).await.unwrap();
    let left = client
        .list(&List {
            prefix: &prefix,
            delimiter: None,
            start_after: None,
            max_keys: 10,
            continuation: None,
        })
        .await
        .unwrap();
    assert_eq!(names(&left), Vec::<&str>::new());
}

/// A bucket behind a cache that keeps the first answer to each key's GET, and
/// is told of no write.
struct Cached {
    bucket: FsBucket,
    answers: Mutex<HashMap<String, (Bytes, String)>>,
}

#[async_trait::async_trait]
impl Bucket for Cached {
    async fn put(&self, key: &Key, bytes: Bytes, condition: Condition) -> Result<Put, BucketError> {
        self.bucket.put(key, bytes, condition).await
    }

    async fn get(
        &self,
        key: &Key,
        range: Option<Range<u64>>,
    ) -> Result<Option<(Bytes, String)>, BucketError> {
        let answers = || self.answers.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(answer) = answers().get(key.as_str()) {
            return Ok(Some(answer.clone()));
        }
        let answer = self.bucket.get(key, range).await?;
        if let Some(answer) = &answer {
            answers().insert(key.as_str().to_owned(), answer.clone());
        }
        Ok(answer)
    }

    async fn head(&self, key: &Key) -> Result<Option<u64>, BucketError> {
        self.bucket.head(key).await
    }

    async fn delete(&self, key: &Key) -> Result<(), BucketError> {
        self.bucket.delete(key).await
    }

    async fn list(&self, request: &List<'_>) -> Result<ListPage, BucketError> {
        self.bucket.list(request).await
    }
}

#[tokio::test]
async fn a_cache_that_serves_a_replaced_object_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let cached = client(Arc::new(Cached {
        bucket: FsBucket::new(dir.path()),
        answers: Mutex::default(),
    }));

    let error = cached.probe_conditional_writes("p/").await.unwrap_err();

    assert!(matches!(error, ProbeError::StaleRead), "{error:?}");
}
