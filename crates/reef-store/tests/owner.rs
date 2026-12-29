//! The ownership fence against Postgres and an S3 server (ADR 0129 decision 8
//! and its amendment).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    reason = "test helpers outside #[test] fns: a panic is the failure report, and a skip is said on stdout"
)]

mod support;

use std::sync::Arc;
use std::time::Duration;

use reef_store::Store;
use reef_store::bucket::fault::{FailPoint, KeyMatch};
use reef_store::clock::SystemClock;
use reef_store::testing::{Knobs, ManualClock};
use support::TestServices;
use support::store::{BY_HAND, TestStore, caller, cause, create_request};
use tokio::time::{sleep, timeout};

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
    timeout(Duration::from_secs(10), async {
        while !store.generation().await.1 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a pending pair");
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
    assert_eq!(new_ended, "advanced");
    assert_eq!(store.generation().await, (before + 1, false));
    assert_eq!(new.hooks().beat().await, "advanced");
}
