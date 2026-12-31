//! The ledger against Postgres and an S3 server: no position is shown that
//! the bucket does not hold with the same chain (ADR 0129 decision 8, G1).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    reason = "test helpers outside #[test] fns: a panic is the failure report, and a skip is said on stdout"
)]

mod support;

use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hyper::body::Bytes;
use reef_api::store::v1;
use reef_store::Store;
use reef_store::bucket::fault::{FailPoint, FaultBucket, KeyMatch};
use reef_store::bucket::{Bucket, BucketError, Condition, Key, List, ListPage, Put};
use reef_store::clock::SystemClock;
use reef_store::testing::ManualClock;
use support::TestServices;
use support::postgres::{OLD, Servers, session};
use support::store::{TestStore, add_operations, caller, cause, create_request, until};
use tokio::sync::Notify;
use tokio::time::timeout;

async fn get(replica: &Store, name: &str) -> Result<v1::Repository, tonic::Status> {
    replica
        .get_repository(
            &caller(),
            v1::GetRepositoryRequest {
                repository: name.to_owned(),
            },
        )
        .await
        .map(|response| response.repository.unwrap())
}

async fn create(replica: &Store, name: &str) -> Result<v1::Repository, tonic::Status> {
    replica
        .create_repository(&caller(), create_request(name))
        .await
        .map(|response| response.repository.unwrap())
}

/// An owner whose bucket a test can fail.
async fn owner(store: &TestStore) -> (Store, Arc<FaultBucket>) {
    let faults = store.faults();
    let replica = store
        .replica_with(faults.clone(), Arc::new(SystemClock))
        .await;
    assert_eq!(replica.hooks().beat().await, "advanced");
    (replica, faults)
}

/// Every attempt at the next ledger PUT fails.
fn fail_ledger_put(faults: &FaultBucket) {
    for _ in 0..3 {
        faults.fail(KeyMatch::Ledger, FailPoint::Put);
    }
}

fn key(repo_id: &str, sequence: u64) -> String {
    format!("l/{repo_id}/log/{:016x}/{sequence:016x}", 1)
}

async fn id_of(store: &TestStore, name: &str) -> (i64, String) {
    let found: i64 = store
        .sql()
        .await
        .query_one("SELECT repo_id FROM repositories WHERE name = $1", &[&name])
        .await
        .unwrap()
        .get(0);
    (found, format!("{:016x}", found.cast_unsigned()))
}

/// The chain the database holds at `sequence`.
async fn chain(store: &TestStore, repo_id: i64, sequence: i64) -> Vec<u8> {
    store
        .sql()
        .await
        .query_one(
            "SELECT decode(id, 'hex') FROM operations WHERE repo_id = $1 AND sequence = $2",
            &[&repo_id, &sequence],
        )
        .await
        .unwrap()
        .get(0)
}

async fn put_record(store: &TestStore, record: &serde_json::Value) {
    let body = Bytes::from(serde_json::to_vec(record).unwrap());
    store
        .client()
        .put(&store.key("meta/owner"), body, Condition::None)
        .await
        .unwrap();
}

async fn blocked(store: &TestStore, repo_id: i64) -> Option<i64> {
    store
        .sql()
        .await
        .query_one(
            "SELECT blocked_sequence FROM repositories WHERE repo_id = $1",
            &[&repo_id],
        )
        .await
        .unwrap()
        .get(0)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_create_whose_ledger_put_fails_is_keyed_by_the_retry() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let (replica, faults) = owner(&store).await;
    fail_ledger_put(&faults);
    let status = create(&replica, "a").await.unwrap_err();
    assert_eq!(status.code(), tonic::Code::Unavailable);
    let (repo_id, hex) = id_of(&store, "a").await;
    assert_eq!(store.object(&key(&hex, 1)).await, None);

    let retried = replica
        .create_repository(&caller(), create_request("a"))
        .await
        .unwrap();
    assert!(retried.already_existed);
    assert_eq!(retried.operation, None);
    assert_eq!(
        store.object(&key(&hex, 1)).await,
        Some(chain(&store, repo_id, 1).await)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_ledger_put_whose_answer_was_lost_is_its_own() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let (replica, faults) = owner(&store).await;
    faults.fail(KeyMatch::Ledger, FailPoint::PutAfter);
    let created = create(&replica, "a").await.unwrap();
    assert_eq!(created.head_sequence, 1);
    let (repo_id, _) = id_of(&store, "a").await;
    assert_eq!(blocked(&store, repo_id).await, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn get_repository_keys_every_position_before_showing_it() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let (replica, _) = owner(&store).await;
    create(&replica, "a").await.unwrap();
    let (repo_id, hex) = id_of(&store, "a").await;
    let sql = store.sql().await;
    add_operations(&sql, repo_id, 2, 4, "one").await;
    assert_eq!(get(&replica, "a").await.unwrap().head_sequence, 4);
    for sequence in 2..=4_i64 {
        assert_eq!(
            store.object(&key(&hex, sequence.cast_unsigned())).await,
            Some(chain(&store, repo_id, sequence).await),
            "{sequence}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replica_that_is_not_the_owner_shows_only_keyed_positions() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let (replica, faults) = owner(&store).await;
    create(&replica, "keyed").await.unwrap();
    fail_ledger_put(&faults);
    create(&replica, "unkeyed").await.unwrap_err();

    let other = store.replica().await;
    assert!(!other.hooks().is_owner_valid());
    assert_eq!(get(&other, "keyed").await.unwrap().head_sequence, 1);
    let status = get(&other, "unkeyed").await.unwrap_err();
    assert_eq!(cause(&status), "not_owner");
    let (_, hex) = id_of(&store, "unkeyed").await;
    assert_eq!(store.object(&key(&hex, 1)).await, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conflicting_key_blocks_only_its_repository() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let (replica, faults) = owner(&store).await;
    fail_ledger_put(&faults);
    create(&replica, "a").await.unwrap_err();
    let (repo_id, hex) = id_of(&store, "a").await;
    store
        .client()
        .put(
            &store.key(&key(&hex, 1)),
            Bytes::from_static(&[7; 32]),
            Condition::IfNoneMatch,
        )
        .await
        .unwrap();

    let status = get(&replica, "a").await.unwrap_err();
    assert_eq!(cause(&status), "repository_blocked");
    assert_eq!(blocked(&store, repo_id).await, Some(1));
    let status = replica
        .create_repository(&caller(), create_request("a"))
        .await
        .unwrap_err();
    assert_eq!(cause(&status), "repository_blocked");
    create(&replica, "b").await.unwrap();
    assert_eq!(get(&replica, "b").await.unwrap().head_sequence, 1);
}

/// The walk down reads rows as a window does: nothing is compared with a key
/// until the commit after the read is acknowledged.
#[tokio::test(flavor = "multi_thread")]
async fn the_walk_down_compares_nothing_until_its_read_is_acknowledged() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let Some(server) = Servers::primary() else {
        assert!(
            std::env::var("REEF_STORE_TESTS_REQUIRE_SERVICES").as_deref() != Ok("1"),
            "no initdb: set PG_BIN"
        );
        println!("skipped: no initdb (PG_BIN unset)");
        return;
    };
    let mut store = TestStore::new(&services.on_socket(server.dir(), OLD)).await;
    // Its database goes with its server, which by then acknowledges nothing.
    store.leave_database();
    store.init().await;
    let owner = store.owner().await;
    create(&owner, "a").await.unwrap();
    let (repo_id, _) = id_of(&store, "a").await;
    // A mark the database does not bear out, over a key that agrees with it.
    store
        .sql()
        .await
        .execute(
            "UPDATE ledger_heads SET log_chain = sha256('gone') WHERE repo_id = $1",
            &[&repo_id],
        )
        .await
        .unwrap();
    let admin = session(&server.superuser(OLD, store.name())).await;
    wait_for_a_standby_that_is_not_there(&admin).await;

    let answered = timeout(Duration::from_secs(20), get(&owner, "a")).await;

    let status = answered
        .expect("the wait is bounded")
        .expect_err("a position read by nobody's leave is shown");
    assert_eq!(status.code(), tonic::Code::Unavailable, "{status:?}");
}

/// From here on every commit on `admin`'s server waits.
async fn wait_for_a_standby_that_is_not_there(admin: &tokio_postgres::Client) {
    for statement in [
        "ALTER SYSTEM SET synchronous_standby_names = 'absent'",
        "SELECT pg_reload_conf()",
    ] {
        admin.batch_execute(statement).await.unwrap();
    }
    until("the setting is read", async || {
        let set = admin
            .query_one("SHOW synchronous_standby_names", &[])
            .await
            .unwrap();
        set.get::<_, &str>(0) == "absent"
    })
    .await;
}

/// A replica without a lease reads rows that nothing has judged, maybe from a
/// server the database has left, so another history there blocks nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_replica_without_a_lease_blocks_nothing() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let (replica, faults) = owner(&store).await;
    fail_ledger_put(&faults);
    create(&replica, "a").await.unwrap_err();
    let (repo_id, hex) = id_of(&store, "a").await;
    store
        .client()
        .put(
            &store.key(&key(&hex, 1)),
            Bytes::from_static(&[7; 32]),
            Condition::IfNoneMatch,
        )
        .await
        .unwrap();
    let other = store.replica().await;

    let status = get(&other, "a").await.unwrap_err();

    assert_eq!(cause(&status), "not_owner");
    assert_eq!(blocked(&store, repo_id).await, None);
    let status = get(&replica, "a").await.unwrap_err();
    assert_eq!(cause(&status), "repository_blocked");
    assert_eq!(blocked(&store, repo_id).await, Some(1));
}

/// A commit that waits, as for a standby that is gone, has no timeout of the
/// server's. Neither the mark's nor the block's is waited for.
#[tokio::test(flavor = "multi_thread")]
async fn a_mark_or_a_block_that_does_not_commit_is_not_waited_for() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let (replica, faults) = owner(&store).await;
    create(&replica, "behind").await.unwrap();
    let (behind, _) = id_of(&store, "behind").await;
    fail_ledger_put(&faults);
    create(&replica, "forked").await.unwrap_err();
    let (forked, hex) = id_of(&store, "forked").await;
    store
        .client()
        .put(
            &store.key(&key(&hex, 1)),
            Bytes::from_static(&[7; 32]),
            Condition::IfNoneMatch,
        )
        .await
        .unwrap();
    let sql = store.sql().await;
    add_operations(&sql, behind, 2, 2, "kept").await;
    // What changes a mark or blocks now commits only when the test lets it.
    sql.batch_execute(
        "CREATE FUNCTION wait_for_the_test() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN
                 SET LOCAL lock_timeout = 0;
                 PERFORM pg_advisory_xact_lock(7, 7);
                 RETURN NULL;
             END $$;
         CREATE CONSTRAINT TRIGGER held AFTER UPDATE ON ledger_heads
             DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION wait_for_the_test();
         CREATE CONSTRAINT TRIGGER held AFTER UPDATE ON repositories
             DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION wait_for_the_test();",
    )
    .await
    .unwrap();
    let held = store.hold("SELECT pg_advisory_xact_lock(7, 7)").await;

    let (shown, refused) = timeout(Duration::from_secs(12), async {
        tokio::join!(get(&replica, "behind"), get(&replica, "forked"))
    })
    .await
    .expect("neither commit is waited for");

    assert_eq!(shown.unwrap().head_sequence, 2);
    let refused = refused.unwrap_err();
    assert_eq!(refused.code(), tonic::Code::Unavailable);
    assert_eq!(blocked(&store, forked).await, None);
    // Each write kept its connection, so both land once they can.
    held.commit().await;
    until("the block and the mark land", async || {
        let mark = sql
            .query_one(
                "SELECT log_sequence FROM ledger_heads WHERE repo_id = $1",
                &[&behind],
            )
            .await
            .unwrap();
        mark.get::<_, i64>(0) == 2 && blocked(&store, forked).await == Some(1)
    })
    .await;
}

/// A database of the same identity beats while a long history is keyed. From
/// the next window on, this one's rows no longer cover the record.
#[tokio::test(flavor = "multi_thread")]
async fn each_window_is_read_under_the_record_heard_last() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let (replica, faults) = owner(&store).await;
    create(&replica, "a").await.unwrap();
    let (repo_id, hex) = id_of(&store, "a").await;
    // Past one window of 1000 positions above the mark.
    add_operations(&store.sql().await, repo_id, 2, 1200, "long").await;
    faults.fail(KeyMatch::Ledger, FailPoint::Stall(Duration::from_secs(3)));

    let (answered, ()) = tokio::join!(get(&replica, "a"), async {
        until("the first window is being keyed", async || {
            store.object(&key(&hex, 10)).await.is_some()
        })
        .await;
        let mut record = store.record().await;
        let generation = record["generation"].as_u64().unwrap();
        record["generation"] = (generation + 5).into();
        put_record(&store, &record).await;
        replica.hooks().poll().await;
    });

    assert_eq!(cause(&answered.unwrap_err()), "not_owner");
    assert!(store.object(&key(&hex, 1001)).await.is_some());
    assert!(store.object(&key(&hex, 1002)).await.is_none());
}

/// The walk down from a mark that no longer matches reads from whatever
/// server the connection reaches. One whose row the record has passed, as an
/// old primary's has, judges nothing: a block it led to could land on the new
/// one.
#[tokio::test(flavor = "multi_thread")]
async fn the_walk_down_judges_only_rows_that_cover_the_record() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let (replica, _) = owner(&store).await;
    create(&replica, "a").await.unwrap();
    let (repo_id, _) = id_of(&store, "a").await;
    let sql = store.sql().await;
    add_operations(&sql, repo_id, 2, 3, "shown").await;
    get(&replica, "a").await.unwrap();
    // Under the mark at 3, another history at 2.
    sql.execute(
        "DELETE FROM operations WHERE repo_id = $1 AND sequence > 1",
        &[&repo_id],
    )
    .await
    .unwrap();
    add_operations(&sql, repo_id, 2, 2, "other").await;
    let current = store.record().await;
    let mut passed = current.clone();
    passed["generation"] = (passed["generation"].as_u64().unwrap() + 5).into();
    put_record(&store, &passed).await;
    replica.hooks().poll().await;

    let status = get(&replica, "a").await.unwrap_err();

    assert_eq!(cause(&status), "not_owner");
    assert_eq!(blocked(&store, repo_id).await, None);
    // From a row that covers the record, the same walk blocks.
    put_record(&store, &current).await;
    assert!(replica.hooks().poll().await);
    let status = get(&replica, "a").await.unwrap_err();
    assert_eq!(cause(&status), "repository_blocked");
    assert_eq!(blocked(&store, repo_id).await, Some(2));
}

/// A bucket that holds the next ledger GET whose key ends as [`Gate::hold`]
/// said, until it is opened.
struct Gate {
    inner: Arc<dyn Bucket>,
    held: Mutex<Option<String>>,
    reached: Notify,
    open: Notify,
}

impl Gate {
    fn new(inner: Arc<dyn Bucket>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            held: Mutex::new(None),
            reached: Notify::new(),
            open: Notify::new(),
        })
    }

    fn hold(&self, suffix: &str) {
        *self.held.lock().unwrap() = Some(suffix.to_owned());
    }

    fn holds(&self, key: &str) -> bool {
        self.held
            .lock()
            .unwrap()
            .take_if(|suffix| key.contains("/l/") && key.ends_with(suffix.as_str()))
            .is_some()
    }
}

#[async_trait]
impl Bucket for Gate {
    async fn put(&self, key: &Key, bytes: Bytes, condition: Condition) -> Result<Put, BucketError> {
        self.inner.put(key, bytes, condition).await
    }

    async fn get(
        &self,
        key: &Key,
        range: Option<Range<u64>>,
    ) -> Result<Option<(Bytes, String)>, BucketError> {
        if self.holds(key.as_str()) {
            self.reached.notify_one();
            self.open.notified().await;
        }
        self.inner.get(key, range).await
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

/// A repository whose next read walks down two batches of positions, 100 to 37
/// and 36 to 1, and finds another history at 1.
async fn a_walk_of_two_batches(store: &TestStore, replica: &Store) -> i64 {
    create(replica, "a").await.unwrap();
    let (repo_id, _) = id_of(store, "a").await;
    let sql = store.sql().await;
    // A mark at 100 that the database does not bear out, no key above 1, and
    // at 1 a chain that the key there does not hold.
    add_operations(&sql, repo_id, 2, 100, "unkeyed").await;
    sql.execute(
        "UPDATE ledger_heads SET log_sequence = 100, log_chain = sha256('gone') WHERE repo_id = $1",
        &[&repo_id],
    )
    .await
    .unwrap();
    sql.execute(
        "UPDATE operations SET id = encode(sha256('other'), 'hex')
         WHERE repo_id = $1 AND sequence = 1",
        &[&repo_id],
    )
    .await
    .unwrap();
    repo_id
}

/// A walk goes down 64 positions at a time. A database of the same identity
/// that beats while one batch is compared with the keys refuses the next.
#[tokio::test(flavor = "multi_thread")]
async fn each_batch_of_the_walk_is_read_under_the_record_heard_last() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let bucket = Gate::new(store.s3.clone());
    let replica = store
        .replica_with(bucket.clone(), Arc::new(SystemClock))
        .await;
    assert_eq!(replica.hooks().beat().await, "advanced");
    let repo_id = a_walk_of_two_batches(&store, &replica).await;
    bucket.hold("");

    let (answered, ()) = tokio::join!(get(&replica, "a"), async {
        bucket.reached.notified().await;
        let mut record = store.record().await;
        record["generation"] = (record["generation"].as_u64().unwrap() + 5).into();
        put_record(&store, &record).await;
        replica.hooks().poll().await;
        bucket.open.notify_one();
    });

    assert_eq!(cause(&answered.unwrap_err()), "not_owner");
    assert_eq!(blocked(&store, repo_id).await, None);
}

/// A batch read after the lease ended was judged by nothing, so a lease that is
/// back before its keys are compared blocks nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_of_the_walk_read_without_a_lease_blocks_nothing() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let bucket = Gate::new(store.s3.clone());
    let clock = Arc::new(ManualClock::default());
    let replica = store.replica_with(bucket.clone(), clock.clone()).await;
    assert_eq!(replica.hooks().beat().await, "advanced");
    let repo_id = a_walk_of_two_batches(&store, &replica).await;
    let (_, hex) = id_of(&store, "a").await;
    bucket.hold("");

    let (answered, ()) = tokio::join!(get(&replica, "a"), async {
        bucket.reached.notified().await;
        clock.advance(Duration::from_secs(31));
        // The second batch is read now; its key at 1 is its last GET.
        bucket.hold(&key(&hex, 1));
        bucket.open.notify_one();
        bucket.reached.notified().await;
        assert!(replica.hooks().poll().await);
        assert!(replica.hooks().is_owner_valid());
        bucket.open.notify_one();
    });

    assert_eq!(cause(&answered.unwrap_err()), "not_owner");
    assert_eq!(blocked(&store, repo_id).await, None);
}

/// Each window starts at the last position keyed, so what is keyed is one
/// history even when the database is put back under a running ensure: the log
/// tables alone, or with them the store's row and the record.
#[tokio::test(flavor = "multi_thread")]
async fn a_window_continues_the_one_before() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let (replica, faults) = owner(&store).await;
    let sql = store.sql().await;
    for (name, with_the_record) in [("tables", false), ("record", true)] {
        create(&replica, name).await.unwrap();
        let (repo_id, hex) = id_of(&store, name).await;
        add_operations(&sql, repo_id, 2, 1200, "long").await;
        let row = sql
            .query_one(
                "SELECT owner_generation, owner_write_id FROM store_meta",
                &[],
            )
            .await
            .unwrap();
        let (generation, write_id): (i64, Vec<u8>) = (row.get(0), row.get(1));
        let record = store.record().await;
        assert_eq!(replica.hooks().beat().await, "advanced");
        assert!(replica.hooks().poll().await);
        faults.fail(KeyMatch::Ledger, FailPoint::Stall(Duration::from_secs(3)));

        let (answered, ()) = tokio::join!(get(&replica, name), async {
            until("the first window is being keyed", async || {
                store.object(&key(&hex, 10)).await.is_some()
            })
            .await;
            // Another history from 901 up, across the window's end.
            sql.execute(
                "DELETE FROM operations WHERE repo_id = $1 AND sequence > 900",
                &[&repo_id],
            )
            .await
            .unwrap();
            add_operations(&sql, repo_id, 901, 1200, "other").await;
            if with_the_record {
                sql.execute(
                    "UPDATE store_meta SET owner_generation = $1, owner_write_id = $2",
                    &[&generation, &write_id],
                )
                .await
                .unwrap();
                put_record(&store, &record).await;
                assert!(replica.hooks().poll().await);
            }
        });

        let status = answered.expect_err(name);
        assert_eq!(status.code(), tonic::Code::Unavailable, "{status:?}");
        assert!(store.object(&key(&hex, 1002)).await.is_none(), "{name}");
        // And the next caller finds the two histories apart.
        let status = get(&replica, name).await.expect_err(name);
        assert_eq!(cause(&status), "repository_blocked", "{name}");
        assert_eq!(blocked(&store, repo_id).await, Some(1001), "{name}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_fast_path_rechecks_the_chain() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let (replica, _) = owner(&store).await;
    create(&replica, "a").await.unwrap();
    let (repo_id, _) = id_of(&store, "a").await;
    let sql = store.sql().await;
    add_operations(&sql, repo_id, 2, 3, "shown").await;
    assert_eq!(get(&replica, "a").await.unwrap().head_sequence, 3);

    // A hand rollback to sequence 2 with another history there, which keeps
    // `ledger_heads` and its mark at 3. The head is at or below the mark.
    store
        .sql()
        .await
        .execute(
            "DELETE FROM operations WHERE repo_id = $1 AND sequence > 1",
            &[&repo_id],
        )
        .await
        .unwrap();
    add_operations(&sql, repo_id, 2, 2, "restored").await;
    let status = get(&replica, "a").await.unwrap_err();
    assert_eq!(cause(&status), "repository_blocked");
    assert_eq!(blocked(&store, repo_id).await, Some(2));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_that_agrees_with_the_ledger_moves_the_mark_down() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let (replica, _) = owner(&store).await;
    create(&replica, "a").await.unwrap();
    let (repo_id, _) = id_of(&store, "a").await;
    let sql = store.sql().await;
    add_operations(&sql, repo_id, 2, 3, "one").await;
    assert_eq!(get(&replica, "a").await.unwrap().head_sequence, 3);
    // Sequence 3 is gone, and nothing else moved.
    sql.execute(
        "DELETE FROM operations WHERE repo_id = $1 AND sequence = 3",
        &[&repo_id],
    )
    .await
    .unwrap();
    add_operations(&sql, repo_id, 3, 2, "none").await;
    let mark = async || {
        sql.query_one(
            "SELECT log_sequence FROM ledger_heads WHERE repo_id = $1",
            &[&repo_id],
        )
        .await
        .unwrap()
        .get::<_, i64>(0)
    };
    // A replica without a lease shows what the keys hold, and moves no mark.
    let other = store.replica().await;
    assert_eq!(get(&other, "a").await.unwrap().head_sequence, 2);
    assert_eq!(mark().await, 3);
    assert_eq!(get(&replica, "a").await.unwrap().head_sequence, 2);
    assert_eq!(mark().await, 2);
    // A sequence 3 of another history is caught when it is shown.
    add_operations(&sql, repo_id, 3, 3, "two").await;
    let status = get(&replica, "a").await.unwrap_err();
    assert_eq!(cause(&status), "repository_blocked");
}

/// A bucket whose ledger PUTs never answer once `armed`, and how many wait.
struct HeldLedger {
    inner: Arc<dyn Bucket>,
    armed: AtomicBool,
    waiting: AtomicUsize,
}

#[async_trait]
impl Bucket for HeldLedger {
    async fn put(&self, key: &Key, bytes: Bytes, condition: Condition) -> Result<Put, BucketError> {
        if self.armed.load(Ordering::SeqCst) && key.as_str().contains("/l/") {
            self.waiting.fetch_add(1, Ordering::SeqCst);
            std::future::pending::<()>().await;
        }
        self.inner.put(key, bytes, condition).await
    }

    async fn get(
        &self,
        key: &Key,
        range: Option<Range<u64>>,
    ) -> Result<Option<(Bytes, String)>, BucketError> {
        self.inner.get(key, range).await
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

#[tokio::test(flavor = "multi_thread")]
async fn the_heartbeat_does_not_wait_for_the_replicas_other_requests() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let bucket = Arc::new(HeldLedger {
        inner: store.s3.clone(),
        armed: AtomicBool::new(false),
        waiting: AtomicUsize::new(0),
    });
    let replica = Arc::new(
        store
            .replica_with(bucket.clone(), Arc::new(SystemClock))
            .await,
    );
    assert_eq!(replica.hooks().beat().await, "advanced");
    create(&replica, "a").await.unwrap();
    let (repo, _) = id_of(&store, "a").await;
    let sql = store.sql().await;
    add_operations(&sql, repo, 2, 100, "one").await;

    bucket.armed.store(true, Ordering::SeqCst);
    // Sixteen PUTs each: more than the replica's 64 slots.
    let reads: Vec<_> = (0..5)
        .map(|_| {
            let replica = replica.clone();
            tokio::spawn(async move { get(&replica, "a").await })
        })
        .collect();
    until("every slot is held", async || {
        bucket.waiting.load(Ordering::SeqCst) == 64
    })
    .await;

    let ended = timeout(Duration::from_secs(3), replica.hooks().beat())
        .await
        .expect("the beat does not queue behind the ledger's PUTs");
    assert_eq!(ended, "advanced");
    for read in reads {
        read.abort();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_position_the_database_no_longer_holds_is_not_shown() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let (replica, _) = owner(&store).await;
    // The head outlives its operation, and then an operation below the head
    // is the one that is gone.
    for (name, gone) in [("head", 3), ("hole", 2)] {
        create(&replica, name).await.unwrap();
        let (repo, id) = id_of(&store, name).await;
        let sql = store.sql().await;
        add_operations(&sql, repo, 2, 3, name).await;
        store
            .sql()
            .await
            .execute(
                "DELETE FROM operations WHERE repo_id = $1 AND sequence = $2",
                &[&repo, &i64::from(gone)],
            )
            .await
            .unwrap();

        let refused = get(&replica, name).await.expect_err(name);

        assert_eq!(refused.code(), tonic::Code::Unavailable, "{refused:?}");
        assert_eq!(blocked(&store, repo).await, None);
        assert_eq!(store.object(&key(&id, 3)).await, None, "{name}");
    }
}

/// A commit whose session ends while it waits for the standby shows on that
/// server, and nobody was told of it. Nothing is keyed from it: the commit
/// that follows the read waits for the standby too.
#[tokio::test(flavor = "multi_thread")]
async fn an_unacknowledged_position_is_never_keyed() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let Some(server) = Servers::primary() else {
        assert!(
            std::env::var("REEF_STORE_TESTS_REQUIRE_SERVICES").as_deref() != Ok("1"),
            "no initdb: set PG_BIN"
        );
        println!("skipped: no initdb (PG_BIN unset)");
        return;
    };
    let mut store = TestStore::new(&services.on_socket(server.dir(), OLD)).await;
    // Its database goes with its server, which by then acknowledges nothing.
    store.leave_database();
    store.init().await;
    let owner = store.owner().await;
    let admin = session(&server.superuser(OLD, store.name())).await;
    wait_for_a_standby_that_is_not_there(&admin).await;
    let waiting = async || {
        admin
            .query_opt(
                "SELECT pid FROM pg_stat_activity
                 WHERE datname = current_database() AND wait_event = 'SyncRep'",
                &[],
            )
            .await
            .unwrap()
            .map(|row| row.get::<_, i32>(0))
    };
    let (created, ()) = tokio::join!(create(&owner, "lost"), async {
        until("the commit waits", async || waiting().await.is_some()).await;
        let pid = waiting().await.unwrap();
        admin
            .execute("SELECT pg_terminate_backend($1, 5000)", &[&pid])
            .await
            .unwrap();
    });
    created.unwrap_err();
    let (_, hex) = id_of(&store, "lost").await;

    let answered = timeout(Duration::from_secs(20), get(&owner, "lost")).await;

    let keyed = store.object(&key(&hex, 1)).await.is_some();
    assert!(!keyed, "a position no standby has is keyed");
    let status = answered.expect("the wait is bounded").unwrap_err();
    assert_eq!(status.code(), tonic::Code::Unavailable, "{status:?}");
}

/// The record a window's rows are judged by is taken before its first
/// statement, so a beat that is heard while the rows are read refuses nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_position_read_before_a_beat_is_keyed() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let (holder, faults) = owner(&store).await;
    fail_ledger_put(&faults);
    create(&holder, "a").await.unwrap_err();
    let other = store.replica().await;
    assert!(other.hooks().poll().await);
    // The next read of `store_meta` waits after its snapshot is taken.
    let sql = store.sql().await;
    sql.batch_execute(
        "CREATE SEQUENCE reads;
         GRANT USAGE ON SEQUENCE reads TO PUBLIC;
         CREATE FUNCTION slow_first_read() RETURNS boolean LANGUAGE plpgsql AS
             $$ BEGIN
                    IF nextval('reads') = 1 THEN
                        PERFORM set_config('lock_timeout', '0', true);
                        PERFORM pg_advisory_xact_lock(1, 3);
                    END IF;
                    RETURN true;
                END $$;
         ALTER TABLE store_meta ENABLE ROW LEVEL SECURITY, FORCE ROW LEVEL SECURITY;
         CREATE POLICY slow_first_read ON store_meta USING (slow_first_read())
             WITH CHECK (true);
         SELECT pg_advisory_lock(1, 3);",
    )
    .await
    .unwrap();

    let (shown, ()) = tokio::join!(get(&other, "a"), async {
        store.until_blocked(1).await;
        assert_eq!(holder.hooks().beat().await, "advanced");
        assert!(other.hooks().poll().await);
        sql.batch_execute("SELECT pg_advisory_unlock(1, 3)")
            .await
            .unwrap();
    });

    assert_eq!(shown.unwrap().head_sequence, 1);
    let (_, hex) = id_of(&store, "a").await;
    assert!(store.object(&key(&hex, 1)).await.is_some());
}

/// A bucket that holds the first ledger PUT whose key ends as
/// [`HeldPut::hold`] said, until it is opened.
struct HeldPut {
    inner: Arc<dyn Bucket>,
    held: Mutex<Option<String>>,
    reached: Notify,
    open: Notify,
}

impl HeldPut {
    fn new(inner: Arc<dyn Bucket>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            held: Mutex::new(None),
            reached: Notify::new(),
            open: Notify::new(),
        })
    }

    fn hold(&self, suffix: &str) {
        *self.held.lock().unwrap() = Some(suffix.to_owned());
    }
}

#[async_trait]
impl Bucket for HeldPut {
    async fn put(&self, key: &Key, bytes: Bytes, condition: Condition) -> Result<Put, BucketError> {
        let held = self
            .held
            .lock()
            .unwrap()
            .take_if(|suffix| key.as_str().ends_with(suffix.as_str()));
        if held.is_some() {
            self.reached.notify_one();
            self.open.notified().await;
        }
        self.inner.put(key, bytes, condition).await
    }

    async fn get(
        &self,
        key: &Key,
        range: Option<Range<u64>>,
    ) -> Result<Option<(Bytes, String)>, BucketError> {
        self.inner.get(key, range).await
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

async fn mark(store: &TestStore, repo_id: i64) -> i64 {
    store
        .sql()
        .await
        .query_one(
            "SELECT log_sequence FROM ledger_heads WHERE repo_id = $1",
            &[&repo_id],
        )
        .await
        .unwrap()
        .get(0)
}

/// Positions are keyed 1,000 at a time. A call that is cut off has recorded
/// the windows it finished, so the next one does not start over.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_that_is_cut_off_keeps_the_windows_it_keyed() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let bucket = HeldPut::new(store.s3.clone());
    let replica = store
        .replica_with(bucket.clone(), Arc::new(SystemClock))
        .await;
    assert_eq!(replica.hooks().beat().await, "advanced");
    create(&replica, "a").await.unwrap();
    let (repo_id, hex) = id_of(&store, "a").await;
    add_operations(&store.sql().await, repo_id, 2, 2500, "long").await;
    // In the second window, which ends at 2001.
    bucket.hold(&key(&hex, 1500));

    let cut_off = timeout(Duration::from_secs(20), async {
        tokio::select! {
            answered = get(&replica, "a") => answered.map(drop),
            () = async {
                bucket.reached.notified().await;
            } => Ok(()),
        }
    })
    .await;

    cut_off.expect("the second window is reached").unwrap();
    assert_eq!(mark(&store, repo_id).await, 1001);
}

/// A window's mark is written only while the lease it was judged with lasts.
#[tokio::test(flavor = "multi_thread")]
async fn a_window_whose_lease_ended_leaves_no_mark() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let bucket = HeldPut::new(store.s3.clone());
    let clock = Arc::new(ManualClock::default());
    let replica = store.replica_with(bucket.clone(), clock.clone()).await;
    assert_eq!(replica.hooks().beat().await, "advanced");
    create(&replica, "a").await.unwrap();
    let (repo_id, hex) = id_of(&store, "a").await;
    add_operations(&store.sql().await, repo_id, 2, 2500, "long").await;
    // The last key of the first window.
    bucket.hold(&key(&hex, 1001));

    let (answered, ()) = tokio::join!(get(&replica, "a"), async {
        bucket.reached.notified().await;
        clock.advance(Duration::from_secs(31));
        bucket.open.notify_one();
    });

    assert_eq!(cause(&answered.unwrap_err()), "not_owner");
    assert_eq!(mark(&store, repo_id).await, 1);
}
