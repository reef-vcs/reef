//! The ownership fence against Postgres and an S3 server (ADR 0129 decision 8
//! and its amendment).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    reason = "test helpers outside #[test] fns: a panic is the failure report, and a skip is said on stdout"
)]

mod support;

use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use hyper::body::Bytes;
use reef_store::Store;
use reef_store::bucket::fault::{FailPoint, KeyMatch};
use reef_store::bucket::{Bucket, BucketError, Condition, Key, List, ListPage, Put};
use reef_store::clock::SystemClock;
use reef_store::testing::{Knobs, ManualClock};
use support::TestServices;
use support::store::{BY_HAND, TestStore, caller, cause, create_request, until};
use tokio::time::{Instant, sleep, timeout};

async fn create(replica: &Store, name: &str) -> Result<(), tonic::Status> {
    replica
        .create_repository(&caller(), create_request(name))
        .await
        .map(drop)
}

async fn refused(replica: &Store, name: &str) {
    let status = create(replica, name).await.unwrap_err();
    assert_eq!(cause(&status), "not_owner", "{status:?}");
}

/// The sessions holding the ownership lock on the store's database.
async fn holders(store: &TestStore) -> Vec<i32> {
    store
        .sql()
        .await
        .query(
            "SELECT pid FROM pg_locks
             WHERE locktype = 'advisory' AND classid = 1380271430 AND objid = 3
               AND objsubid = 2 AND granted
               AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|row| row.get(0))
        .collect()
}

/// Ends the lock holder's session, as a restarted server or a failed network
/// does.
async fn end_lock_session(store: &TestStore) {
    let sql = store.sql().await;
    for pid in holders(store).await {
        sql.execute("SELECT pg_terminate_backend($1)", &[&pid])
            .await
            .unwrap();
    }
}

async fn until_pair_is_pending(store: &TestStore) {
    until("a pending pair", async || store.generation().await.1).await;
}

/// The record's PUT: the one body a beat writes, longer than any other but
/// an object.
const RECORD_PUT: KeyMatch = KeyMatch::LargerThan(64);

/// Writes `record` over `meta/owner`, as another writer of the bucket does.
async fn write_record(store: &TestStore, record: &serde_json::Value) {
    store
        .client()
        .put(
            &store.key("meta/owner"),
            Bytes::from(serde_json::to_vec(record).unwrap()),
            Condition::None,
        )
        .await
        .unwrap();
}

/// `store_meta`'s pair's `write_id`, as hex.
async fn pending_write_id(store: &TestStore) -> Option<String> {
    store
        .sql()
        .await
        .query_one(
            "SELECT encode(owner_pending_write_id, 'hex') FROM store_meta",
            &[],
        )
        .await
        .unwrap()
        .get(0)
}

#[tokio::test(flavor = "multi_thread")]
async fn the_heartbeat_advances_and_one_replica_holds_it() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let knobs = Knobs {
        beat: Duration::from_millis(100),
        retry: Duration::from_millis(50),
        poll: Duration::from_millis(30),
        background: true,
        ..Knobs::default()
    };
    let mut replicas = Vec::new();
    for _ in 0..2 {
        replicas.push(
            Store::open_with(
                &store.config,
                store.s3.clone(),
                Arc::new(SystemClock),
                knobs,
            )
            .await
            .unwrap(),
        );
    }
    let (first, _) = store.generation().await;
    timeout(Duration::from_secs(10), async {
        while store.generation().await.0 < first + 5 {
            assert!(holders(&store).await.len() <= 1);
            sleep(Duration::from_millis(30)).await;
        }
        while !replicas
            .iter()
            .all(|replica| replica.hooks().is_owner_valid())
        {
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("the generation advances and both replicas see it");
    assert_eq!(holders(&store).await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_heartbeat_whose_put_landed_but_failed_keeps_ownership() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let faults = store.faults();
    let replica = store
        .replica_with(faults.clone(), Arc::new(SystemClock))
        .await;
    faults.fail(KeyMatch::Meta, FailPoint::PutAfter);
    assert_eq!(replica.hooks().beat().await, "advanced");
    assert!(replica.hooks().is_owner_valid());
    assert_eq!(replica.hooks().beat().await, "advanced");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replica_writes_only_once_owner_valid() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let holder = store.replica().await;
    let other = store.replica().await;
    refused(&holder, "a").await;
    refused(&other, "a").await;
    // The holder dates its first advance from its own read before it.
    assert_eq!(holder.hooks().beat().await, "advanced");
    create(&holder, "a").await.unwrap();
    other.hooks().poll().await;
    refused(&other, "b").await;
    assert_eq!(holder.hooks().beat().await, "advanced");
    assert_eq!(other.hooks().beat().await, "not_holder");
    other.hooks().poll().await;
    create(&other, "b").await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replica_that_sees_no_advance_for_30_s_stops_writing() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let clock = Arc::new(ManualClock::default());
    let replica = store.replica_with(store.s3.clone(), clock.clone()).await;
    assert_eq!(replica.hooks().beat().await, "advanced");
    create(&replica, "a").await.unwrap();
    clock.advance(Duration::from_secs(31));
    refused(&replica, "b").await;
    assert_eq!(replica.hooks().beat().await, "advanced");
    create(&replica, "b").await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_write_between_a_beat_and_the_next_poll_is_accepted() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let holder = store.owner().await;
    let other = store.replica().await;
    other.hooks().poll().await;
    assert_eq!(holder.hooks().beat().await, "advanced");
    other.hooks().poll().await;
    assert!(other.hooks().is_owner_valid());
    // The holder beats, and the other replica has not polled since.
    assert_eq!(holder.hooks().beat().await, "advanced");
    create(&other, "a").await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_write_to_a_database_that_fell_behind_is_refused() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let owner = store.owner().await;
    store
        .sql()
        .await
        .execute(
            "UPDATE store_meta SET owner_generation = owner_generation - 1",
            &[],
        )
        .await
        .unwrap();
    assert!(owner.hooks().is_owner_valid());
    refused(&owner, "a").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_of_the_database_never_becomes_owner() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::new(&services).await;
    // Both are reached under one name, so only the database's oid differs.
    store.config.ownership.instance = Some("production".to_owned());
    store.init().await;
    let production = store.owner().await;
    create(&production, "a").await.unwrap();
    let generation = store.record().await["generation"].clone();
    drop(production);

    let copy = format!("{}_copy", store.name());
    let admin = store.admin().await;
    admin
        .execute(
            "SELECT pg_terminate_backend(pid, 5000) FROM pg_stat_activity WHERE datname = $1",
            &[&store.name()],
        )
        .await
        .unwrap();
    admin
        .batch_execute(&format!(
            "CREATE DATABASE {copy} TEMPLATE {0} OWNER {0}",
            store.name()
        ))
        .await
        .unwrap();

    let restored = Store::open_with(
        &store.over_database(&copy),
        store.s3.clone(),
        Arc::new(SystemClock),
        BY_HAND,
    )
    .await
    .unwrap();
    assert_eq!(restored.hooks().beat().await, "not_owner");
    restored.hooks().poll().await;
    assert_eq!(restored.hooks().beat().await, "not_owner");
    assert!(!restored.hooks().is_owner_valid());
    refused(&restored, "b").await;
    // It gave the lock up.
    assert_eq!(holders(&store).await, Vec::<i32>::new());
    assert_eq!(store.record().await["generation"], generation);
    // It still serves what production showed.
    let shown = restored
        .get_repository(reef_api::store::v1::GetRepositoryRequest {
            repository: "a".to_owned(),
        })
        .await
        .unwrap();
    assert_eq!(shown.repository.unwrap().head_sequence, 1);

    drop(restored);
    admin
        .batch_execute(&format!("DROP DATABASE {copy} WITH (FORCE)"))
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_crash_between_the_record_and_the_database_is_finished() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let faults = store.faults();
    let dying = store
        .replica_with(faults.clone(), Arc::new(SystemClock))
        .await;
    let (before, _) = store.generation().await;
    // Its PUT lands after its session has gone, so step 4 never commits.
    faults.fail(
        KeyMatch::LargerThan(0),
        FailPoint::Stall(Duration::from_secs(1)),
    );
    let hooks = dying.hooks();
    let (ended, ()) = tokio::join!(hooks.beat(), async {
        until_pair_is_pending(&store).await;
        end_lock_session(&store).await;
    });
    assert_eq!(ended, "failed");
    assert_eq!(store.generation().await, (before, true));
    assert_eq!(store.record().await["generation"], before + 1);

    let next = store.replica().await;
    assert_eq!(next.hooks().beat().await, "recovered");
    assert_eq!(store.generation().await, (before + 1, false));
    assert_eq!(next.hooks().beat().await, "advanced");
    assert!(next.hooks().is_owner_valid());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_step_four_is_recognized() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let owner = store.owner().await;
    let (generation, _) = store.generation().await;
    let write_id = store.record().await["write_id"]
        .as_str()
        .unwrap()
        .to_owned();
    // A failover lost the last commit: the record is one ahead of the
    // database, which still holds the pair.
    store
        .sql()
        .await
        .execute(
            "UPDATE store_meta SET owner_generation = owner_generation - 1,
                 owner_pending_generation = owner_generation,
                 owner_pending_write_id = decode($1, 'hex')",
            &[&write_id],
        )
        .await
        .unwrap();
    assert_eq!(owner.hooks().beat().await, "recovered");
    assert_eq!(store.generation().await, (generation, false));
    assert_eq!(owner.hooks().beat().await, "advanced");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_holder_finishes_the_old_holders_put() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let (old_faults, new_faults) = (store.faults(), store.faults());
    let old = store
        .replica_with(old_faults.clone(), Arc::new(SystemClock))
        .await;
    let new = store
        .replica_with(new_faults.clone(), Arc::new(SystemClock))
        .await;
    let (before, _) = store.generation().await;
    // The old holder's PUT is still on its way when its session goes. The new
    // holder reads the record before it lands, and PUTs after.
    old_faults.fail(
        KeyMatch::LargerThan(0),
        FailPoint::Stall(Duration::from_secs(1)),
    );
    new_faults.fail(
        KeyMatch::LargerThan(0),
        FailPoint::Stall(Duration::from_secs(3)),
    );
    let (old_hooks, new_hooks) = (old.hooks(), new.hooks());
    let (old_ended, new_ended) = tokio::join!(old_hooks.beat(), async {
        until_pair_is_pending(&store).await;
        end_lock_session(&store).await;
        timeout(Duration::from_secs(5), async {
            while !holders(&store).await.is_empty() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the lock is free");
        new_hooks.beat().await
    });
    assert_eq!(old_ended, "failed");
    // It never saw the generation with no pair pending, so this advance gives
    // it no validity.
    assert_eq!(new_ended, "lapsed");
    assert_eq!(store.generation().await, (before + 1, false));
    assert_eq!(new.hooks().beat().await, "advanced");
    assert!(new.hooks().is_owner_valid());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replica_stopped_by_not_owner_competes_again_once_the_record_is_back() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let replica = store.owner().await;
    let record = store.record().await;
    store
        .client()
        .delete(&store.key("meta/owner"))
        .await
        .unwrap();
    assert_eq!(replica.hooks().beat().await, "not_owner");
    assert_eq!(replica.hooks().beat().await, "not_owner");

    write_record(&store, &record).await;

    let (before, _) = store.generation().await;
    assert_eq!(replica.hooks().beat().await, "advanced");
    assert_eq!(store.generation().await, (before + 1, false));
}

// The driver's half of the fence: the statements and the requests a beat
// makes. The model has its own of both.

#[tokio::test(flavor = "multi_thread")]
async fn a_record_another_writer_replaced_is_not_overwritten() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let faults = store.faults();
    let replica = store
        .replica_with(faults.clone(), Arc::new(SystemClock))
        .await;
    let (before, _) = store.generation().await;
    faults.fail(RECORD_PUT, FailPoint::Stall(Duration::from_secs(1)));
    let hooks = replica.hooks();

    let (ended, foreign) = tokio::join!(hooks.beat(), async {
        until_pair_is_pending(&store).await;
        let mut foreign = store.record().await;
        foreign["owner_id"] = "ff".repeat(16).into();
        write_record(&store, &foreign).await;
        foreign
    });

    assert_eq!(ended, "failed");
    assert_eq!(store.record().await, foreign, "the PUT needs its ETag");
    assert_eq!(
        store.generation().await,
        (before, true),
        "a refused PUT leaves the pair: it may still land"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn no_put_follows_a_commit_that_failed() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let replica = store.replica().await;
    let record = store.record().await;
    let (before, _) = store.generation().await;
    store
        .sql()
        .await
        .batch_execute(
            "CREATE FUNCTION refuse_commit() RETURNS trigger LANGUAGE plpgsql AS
                 $$ BEGIN RAISE EXCEPTION 'refused at commit'; END $$;
             CREATE CONSTRAINT TRIGGER refuse_commit AFTER UPDATE ON store_meta
                 DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION refuse_commit();",
        )
        .await
        .unwrap();

    assert_eq!(replica.hooks().beat().await, "failed");

    assert_eq!(store.record().await, record);
    assert_eq!(store.generation().await, (before, false));
}

#[tokio::test(flavor = "multi_thread")]
async fn step_2_leaves_a_row_that_moved_since_it_was_read() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let replica = store.replica().await;
    let record = store.record().await;
    let (mut generation, _) = store.generation().await;
    let other = "ab".repeat(16);
    // Another holder's pair, then another holder's whole beat.
    for moved in [
        format!(
            "UPDATE store_meta SET owner_pending_generation = owner_generation + 1,
                 owner_pending_write_id = decode('{other}', 'hex')"
        ),
        "UPDATE store_meta SET owner_generation = owner_generation + 1,
             owner_pending_generation = NULL, owner_pending_write_id = NULL"
            .to_owned(),
    ] {
        let row = store.hold(&moved).await;
        let hooks = replica.hooks();
        let (ended, ()) = tokio::join!(hooks.beat(), async {
            store.until_blocked(1).await;
            row.commit().await;
        });
        assert_eq!(ended, "failed", "{moved}");
        assert_eq!(
            holders(&store).await,
            Vec::<i32>::new(),
            "the lock is kept: {moved}"
        );
        assert_eq!(store.record().await, record, "no PUT: {moved}");
        let (now, pending) = store.generation().await;
        if pending {
            assert_eq!(pending_write_id(&store).await, Some(other.clone()));
            store
                .sql()
                .await
                .batch_execute(
                    "UPDATE store_meta SET owner_pending_generation = NULL,
                         owner_pending_write_id = NULL",
                )
                .await
                .unwrap();
        } else {
            generation += 1;
            assert_eq!(now, generation);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn step_4_leaves_a_row_that_moved_since_step_2() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let faults = store.faults();
    let replica = store
        .replica_with(faults.clone(), Arc::new(SystemClock))
        .await;
    let (before, _) = store.generation().await;
    faults.fail(RECORD_PUT, FailPoint::Stall(Duration::from_secs(1)));
    let other = "ab".repeat(16);
    let hooks = replica.hooks();

    let (ended, ()) = tokio::join!(hooks.beat(), async {
        until_pair_is_pending(&store).await;
        store
            .sql()
            .await
            .execute(
                "UPDATE store_meta SET owner_pending_write_id = decode($1::text, 'hex')",
                &[&other],
            )
            .await
            .unwrap();
    });

    assert_eq!(ended, "failed");
    assert_eq!(store.generation().await, (before, true));
    assert_eq!(pending_write_id(&store).await, Some(other));
}

/// Beats once, with `clock` moved 31 s between the read that dates the advance
/// and the record's PUT: step 2 waits on the row's lock meanwhile.
async fn beat_delayed_past_validity(
    store: &TestStore,
    replica: &Store,
    clock: &ManualClock,
) -> &'static str {
    let row = store.hold("SELECT 1 FROM store_meta FOR UPDATE").await;
    let hooks = replica.hooks();
    let (ended, ()) = tokio::join!(hooks.beat(), async {
        store.until_blocked(1).await;
        clock.advance(Duration::from_secs(31));
        row.rollback().await;
    });
    ended
}

#[tokio::test(flavor = "multi_thread")]
async fn an_advance_is_dated_before_its_put() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let clock = Arc::new(ManualClock::default());
    let replica = store.replica_with(store.s3.clone(), clock.clone()).await;

    let ended = beat_delayed_past_validity(&store, &replica, &clock).await;

    assert!(!replica.hooks().is_owner_valid(), "{ended}");
}

#[tokio::test(flavor = "multi_thread")]
async fn only_one_beat_is_hurried_after_an_advance_worth_nothing() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let clock = Arc::new(ManualClock::default());
    let replica = store.replica_with(store.s3.clone(), clock.clone()).await;

    assert_eq!(
        beat_delayed_past_validity(&store, &replica, &clock).await,
        "lapsed"
    );
    // The next one is worth nothing too, and waits as any advance does.
    assert_eq!(
        beat_delayed_past_validity(&store, &replica, &clock).await,
        "advanced"
    );
    assert!(!replica.hooks().is_owner_valid());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_advance_worth_nothing_is_followed_at_once() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let faults = store.faults();
    let clock = Arc::new(ManualClock::default());
    // The first beat's PUT fails, which leaves its pair pending.
    faults.fail(RECORD_PUT, FailPoint::Put);
    let knobs = Knobs {
        beat: Duration::from_secs(3600),
        retry: Duration::from_secs(3),
        poll: Duration::from_secs(3600),
        background: true,
        ..Knobs::default()
    };
    let replica = Store::open_with(&store.config, faults.clone(), clock.clone(), knobs)
        .await
        .unwrap();
    until_pair_is_pending(&store).await;
    // The outage lasts past the validity: the retry's advance is dated before it.
    clock.advance(Duration::from_secs(31));

    until("the replica is owner-valid", async || {
        replica.hooks().is_owner_valid()
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_poll_is_dated_before_its_statement() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let writer = store.owner().await;
    let clock = Arc::new(ManualClock::default());
    let follower = store.replica_with(store.s3.clone(), clock.clone()).await;
    assert!(follower.hooks().poll().await);

    // A poll whose answer takes 25 s of the follower's clock.
    let table = store
        .hold("LOCK TABLE store_meta IN ACCESS EXCLUSIVE MODE")
        .await;
    let hooks = follower.hooks();
    let (polled, ()) = tokio::join!(hooks.poll(), async {
        store.until_blocked(1).await;
        clock.advance(Duration::from_secs(25));
        table.rollback().await;
    });
    assert!(polled);

    assert_eq!(writer.hooks().beat().await, "advanced");
    assert!(follower.hooks().poll().await);
    assert!(follower.hooks().is_owner_valid());
    clock.advance(Duration::from_secs(6));
    assert!(!follower.hooks().is_owner_valid());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_poll_that_sees_a_pending_pair_does_not_move_the_date() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let faults = store.faults();
    let writer = store
        .replica_with(faults.clone(), Arc::new(SystemClock))
        .await;
    assert_eq!(writer.hooks().beat().await, "advanced");
    let clock = Arc::new(ManualClock::default());
    let follower = store.replica_with(store.s3.clone(), clock.clone()).await;
    assert!(follower.hooks().poll().await);

    faults.fail(RECORD_PUT, FailPoint::Put);
    assert_eq!(writer.hooks().beat().await, "failed");
    clock.advance(Duration::from_secs(25));
    assert!(follower.hooks().poll().await);

    assert_eq!(writer.hooks().beat().await, "advanced");
    assert!(follower.hooks().poll().await);
    assert!(follower.hooks().is_owner_valid());
    clock.advance(Duration::from_secs(6));
    assert!(!follower.hooks().is_owner_valid());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_beat_that_ends_in_not_owner_releases_the_lock() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let replica = store.owner().await;
    store
        .client()
        .delete(&store.key("meta/owner"))
        .await
        .unwrap();

    assert_eq!(replica.hooks().beat().await, "not_owner");

    assert_eq!(holders(&store).await, Vec::<i32>::new());
}

/// A stopped replica that took the lock to find out would keep it from one
/// that can use it.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_replica_reads_the_record_before_it_asks_for_the_lock() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let replica = store.owner().await;
    store
        .client()
        .delete(&store.key("meta/owner"))
        .await
        .unwrap();
    assert_eq!(replica.hooks().beat().await, "not_owner");
    let sql = store.sql().await;
    sql.batch_execute("SELECT pg_advisory_lock(1380271430, 3)")
        .await
        .unwrap();

    assert_eq!(replica.hooks().beat().await, "not_owner");
}

/// Has every later session of the store read the server's start time from a
/// table, so that a test can make one server look like another.
async fn a_server_that_can_change(store: &TestStore) {
    let role = store.name();
    store
        .sql()
        .await
        .batch_execute(&format!(
            "CREATE SCHEMA shadow;
             CREATE TABLE shadow.run AS SELECT pg_postmaster_start_time() AS started;
             CREATE FUNCTION shadow.pg_postmaster_start_time() RETURNS timestamptz
                 LANGUAGE sql STABLE AS 'SELECT started FROM shadow.run';
             GRANT USAGE ON SCHEMA shadow TO {role};
             GRANT SELECT ON shadow.run TO {role};
             ALTER ROLE {role} IN DATABASE {role}
                 SET search_path = public, shadow, pg_catalog"
        ))
        .await
        .unwrap();
}

async fn fail_over(store: &TestStore) {
    store
        .sql()
        .await
        .batch_execute("UPDATE shadow.run SET started = started + interval '1 minute'")
        .await
        .unwrap();
}

/// The read before the advance came from a server that may have gone on
/// answering long after the advance was made elsewhere.
#[tokio::test(flavor = "multi_thread")]
async fn an_advance_first_seen_from_another_server_gives_no_validity() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    a_server_that_can_change(&store).await;
    let holder = store.replica().await;
    let (polls, writes) = (store.replica().await, store.replica().await);
    assert!(polls.hooks().poll().await);
    assert!(writes.hooks().poll().await);
    assert_eq!(holder.hooks().beat().await, "advanced");

    fail_over(&store).await;

    assert!(polls.hooks().poll().await);
    assert!(!polls.hooks().is_owner_valid());
    refused(&writes, "made").await;

    assert_eq!(holder.hooks().beat().await, "advanced");
    assert!(polls.hooks().poll().await);
    assert!(polls.hooks().is_owner_valid());
}

/// Validity runs from the read before a beat's PUT, so a slow PUT must not
/// also push the next beat back.
#[tokio::test(flavor = "multi_thread")]
async fn the_next_beat_is_counted_from_the_start_of_the_last() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let faults = store.faults();
    for _ in 0..10 {
        faults.fail(RECORD_PUT, FailPoint::Stall(Duration::from_secs(1)));
    }
    let knobs = Knobs {
        beat: Duration::from_secs(2),
        background: true,
        ..BY_HAND
    };
    let _replica = Store::open_with(&store.config, faults, Arc::new(SystemClock), knobs)
        .await
        .unwrap();
    let advance_past = async |generation: i64| {
        until("the generation advances", async || {
            store.generation().await.0 > generation
        })
        .await;
        (store.generation().await.0, Instant::now())
    };
    let (first, at_first) = advance_past(store.generation().await.0).await;
    let (second, _) = advance_past(first).await;
    let (_, at_third) = advance_past(second).await;

    let two_beats = at_third - at_first;
    assert!(two_beats < Duration::from_secs(5), "{two_beats:?}");
}

/// A bucket whose reads panic once `armed`.
struct Panics {
    inner: Arc<dyn Bucket>,
    armed: AtomicBool,
}

#[async_trait]
impl Bucket for Panics {
    async fn put(&self, key: &Key, bytes: Bytes, condition: Condition) -> Result<Put, BucketError> {
        self.inner.put(key, bytes, condition).await
    }

    async fn get(
        &self,
        key: &Key,
        range: Option<Range<u64>>,
    ) -> Result<Option<(Bytes, String)>, BucketError> {
        assert!(!self.armed.load(Ordering::SeqCst), "the bucket panicked");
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
async fn a_heartbeat_that_panics_ends_the_replica_with_an_error() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let bucket = Arc::new(Panics {
        inner: store.s3.clone(),
        armed: AtomicBool::new(false),
    });
    let knobs = Knobs {
        beat: Duration::from_millis(200),
        background: true,
        ..BY_HAND
    };
    let replica = Store::open_with(&store.config, bucket.clone(), Arc::new(SystemClock), knobs)
        .await
        .unwrap();
    timeout(Duration::from_secs(1), replica.stopped())
        .await
        .expect_err("the loops run");

    bucket.armed.store(true, Ordering::SeqCst);

    let ended = timeout(Duration::from_secs(10), replica.stopped())
        .await
        .expect("the heartbeat's end is seen");
    assert!(ended.to_string().contains("the bucket panicked"), "{ended}");
}
