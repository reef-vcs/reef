//! What a replica does when Postgres stops answering it, and how it verifies
//! the server it reaches (ADR 0129 decisions 3 and 13).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    reason = "test helpers outside #[test] fns: a panic is the failure report, and a skip is said on stdout"
)]

mod support;

use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use reef_api::store::auth::ScopeAuthorizer;
use reef_api::store::v1;
use reef_store::Store;
use reef_store::bucket::Condition;
use reef_store::bucket::fault::{FailPoint, KeyMatch};
use reef_store::clock::SystemClock;
use reef_store::config::Config;
use reef_store::testing::{Knobs, ManualClock};
use tokio::time::{Instant, sleep, timeout};

use support::TestServices;
use support::postgres::{OLD, Servers, session};
use support::store::{
    BY_HAND, CALLER, TestStore, add_operations, caller, cause, create_request, until,
};

/// Loops that run often, with short limits on a turn and a poll.
fn often() -> Knobs {
    Knobs {
        beat: Duration::from_millis(200),
        retry: Duration::from_millis(100),
        poll: Duration::from_millis(200),
        background: true,
        turn_limit: Duration::from_secs(3),
        poll_limit: Duration::from_secs(2),
        statement_limit: Duration::from_secs(1),
    }
}

/// A store whose replicas are one database to the fence, whatever address they
/// reach it by.
async fn store_reached_two_ways(services: &TestServices) -> TestStore {
    let mut store = TestStore::new(services).await;
    store.config.ownership.instance = Some("behind-a-peer".to_owned());
    store.init().await;
    store
}

async fn advances(store: &TestStore) {
    let before = store.generation().await;
    until("the generation advances", async || {
        store.generation().await > before
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_heartbeat_outlives_a_database_that_stops_answering() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = store_reached_two_ways(&services).await;
    let peer = store.proxy(None).await;
    // No poll, so that the connection the peer holds is the heartbeat's.
    let knobs = Knobs {
        poll: Duration::from_secs(3600),
        ..often()
    };
    let _replica = Store::open_with(
        &store.through(&peer),
        store.s3.clone(),
        Arc::new(SystemClock),
        knobs,
    )
    .await
    .unwrap();
    advances(&store).await;

    peer.silence();
    until("the heartbeat connects again", async || peer.held() > 0).await;
    peer.resume();

    advances(&store).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_poll_outlives_connections_that_stop_answering() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = store_reached_two_ways(&services).await;
    let _writer = Store::open_with(
        &store.config,
        store.s3.clone(),
        Arc::new(SystemClock),
        often(),
    )
    .await
    .unwrap();
    advances(&store).await;
    let peer = store.proxy(None).await;
    let clock = Arc::new(ManualClock::default());
    let follower = Store::open_with(
        &store.through(&peer),
        store.s3.clone(),
        clock.clone(),
        often(),
    )
    .await
    .unwrap();
    until("the follower is owner-valid", async || {
        follower.hooks().is_owner_valid()
    })
    .await;

    peer.cut();
    clock.advance(Duration::from_secs(31));
    assert!(!follower.hooks().is_owner_valid());

    until("the follower is owner-valid again", async || {
        follower.hooks().is_owner_valid()
    })
    .await;
}

/// The idle backends whose last statement read a repository, which only a
/// pooled connection does.
async fn reading_backends(store: &TestStore) -> Vec<i32> {
    store
        .sql()
        .await
        .query(
            "SELECT pid FROM pg_stat_activity
             WHERE usename = $1 AND state = 'idle' AND query LIKE '%FROM repositories%'
             ORDER BY pid",
            &[&store.name()],
        )
        .await
        .unwrap()
        .iter()
        .map(|row| row.get(0))
        .collect()
}

/// Makes the commit of every new repository wait, as it does for a synchronous
/// standby: no timeout of the pool's ends it. The wait lasts as long as the
/// session returned.
async fn hold_commits(store: &TestStore) -> tokio_postgres::Client {
    let sql = store.sql().await;
    sql.batch_execute(
        "CREATE FUNCTION hold_commit() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN
                    PERFORM set_config('lock_timeout', '0', true);
                    PERFORM pg_advisory_xact_lock(1, 1);
                    RETURN NULL;
                END $$;
         CREATE CONSTRAINT TRIGGER hold_commit AFTER INSERT ON repositories
             DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION hold_commit();
         SELECT pg_advisory_lock(1, 1);",
    )
    .await
    .unwrap();
    sql
}

/// The backend whose commit waits for a lock. Its wait is not shown for a
/// moment while Postgres looks for a deadlock, so this is polled.
async fn waiting_commit(sql: &tokio_postgres::Client, store: &TestStore) -> Option<i32> {
    sql.query_opt(
        "SELECT pid FROM pg_stat_activity
         WHERE usename = $1 AND wait_event = 'advisory' AND query = 'COMMIT'",
        &[&store.name()],
    )
    .await
    .unwrap()
    .map(|row| row.get(0))
}

/// Waits until a create of `replica`'s is held at its commit, and drops it.
async fn give_up_on_a_held_create(
    replica: &Store,
    sql: &tokio_postgres::Client,
    store: &TestStore,
) {
    let writer = caller();
    tokio::select! {
        created = replica.create_repository(&writer, create_request("held")) => {
            panic!("the commit was not held: {created:?}")
        }
        () = until("the commit waits", async || {
            waiting_commit(sql, store).await.is_some()
        }) => {}
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_create_keeps_its_connection_until_postgres_answers() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::new(&services).await;
    // One for the writes, and one for everything else.
    store.config.database.max_connections = 2;
    store.init().await;
    let owner = store.owner().await;
    let sql = hold_commits(&store).await;
    give_up_on_a_held_create(&owner, &sql, &store).await;

    let read = || {
        owner.get_repository(
            &CALLER,
            v1::GetRepositoryRequest {
                repository: "absent".to_owned(),
            },
        )
    };
    let answer = timeout(Duration::from_secs(5), read())
        .await
        .expect("the read does not queue behind the commit")
        .expect_err("nothing is named `absent`");
    assert_eq!(answer.code(), tonic::Code::NotFound, "{answer:?}");
    // A connection that was answered goes back to the pool: the same backend
    // answers the next read.
    let pooled = reading_backends(&store).await;
    assert_eq!(pooled.len(), 1, "one connection is in the pool");
    for _ in 0..3 {
        read().await.expect_err("nothing is named `absent`");
    }
    assert_eq!(reading_backends(&store).await, pooled);

    // The held commit has the writes' share, so the next create is refused.
    let writer = caller();
    let refused = timeout(
        Duration::from_secs(5),
        owner.create_repository(&writer, create_request("next")),
    )
    .await
    .expect("a create does not queue without end")
    .expect_err("the writes' share is held");
    assert_eq!(cause(&refused), "writes_waiting", "{refused:?}");
    assert!(waiting_commit(&sql, &store).await.is_some());

    sql.batch_execute("SELECT pg_advisory_unlock(1, 1)")
        .await
        .unwrap();
    until("the writes' share is free", async || {
        owner
            .create_repository(&writer, create_request("next"))
            .await
            .is_ok()
    })
    .await;
    let held = owner
        .create_repository(&writer, create_request("held"))
        .await
        .unwrap();
    assert!(held.already_existed, "the create went on after its caller");
}

/// A write goes on after its caller has left, but not after its replica.
#[tokio::test(flavor = "multi_thread")]
async fn dropping_the_store_ends_the_writes_it_waits_for() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::new(&services).await;
    store.init().await;
    // So that a server process ends when its client closes the connection.
    store
        .sql()
        .await
        .batch_execute(&format!(
            "ALTER ROLE {} SET client_connection_check_interval = '100ms'",
            store.name()
        ))
        .await
        .unwrap();
    let owner = store.owner().await;
    let sql = hold_commits(&store).await;
    give_up_on_a_held_create(&owner, &sql, &store).await;
    sleep(Duration::from_millis(500)).await;
    assert!(
        waiting_commit(&sql, &store).await.is_some(),
        "the write ended with its caller"
    );

    drop(owner);

    until("the connection is closed", async || {
        sql.query_opt(
            "SELECT 1 FROM pg_stat_activity WHERE usename = $1 AND query = 'COMMIT'",
            &[&store.name()],
        )
        .await
        .unwrap()
        .is_none()
    })
    .await;
}

/// Two beats acknowledged after a write was sent show that it waits on a
/// server the database has left. Its connection is closed and its share freed,
/// and Postgres is sent no request to cancel, which would answer a waiting
/// commit with success.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_is_given_up_once_the_record_has_advanced_twice() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::new(&services).await;
    store.config.database.max_connections = 2;
    store.init().await;
    let owner = store.owner().await;
    let sql = hold_commits(&store).await;
    let waiting = async || {
        sql.query_one(
            "SELECT count(*) FROM pg_stat_activity
             WHERE usename = $1 AND wait_event = 'advisory' AND query = 'COMMIT'",
            &[&store.name()],
        )
        .await
        .unwrap()
        .get::<_, i64>(0)
    };
    // A beat does not hear its own PUT: the next GET does.
    assert!(owner.hooks().poll().await);
    let writer = caller();
    let mut held = pin!(owner.create_repository(&writer, create_request("held")));
    tokio::select! {
        created = &mut held => panic!("the commit was not held: {created:?}"),
        () = until("the commit waits", async || waiting().await == 1) => {}
    }

    assert_eq!(owner.hooks().beat().await, "advanced");
    assert!(owner.hooks().poll().await);
    timeout(Duration::from_secs(2), &mut held)
        .await
        .expect_err("one beat does not give a write up");
    assert_eq!(owner.hooks().beat().await, "advanced");
    assert!(owner.hooks().poll().await);
    let given_up = timeout(Duration::from_secs(5), &mut held)
        .await
        .expect("two beats give it up")
        .expect_err("its outcome is unknown");
    assert_eq!(given_up.code(), tonic::Code::Unavailable, "{given_up:?}");

    // The next create has the share, and the first one's wait was not cancelled.
    let next = owner.create_repository(&writer, create_request("next"));
    tokio::select! {
        created = next => panic!("the commit was not held: {created:?}"),
        () = until("both commits wait", async || waiting().await == 2) => {}
    }
}

/// Has `admin`'s server wait for a standby it does not have.
async fn lose_the_standby(admin: &tokio_postgres::Client) {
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

/// Postgres goes on waiting for a standby that has gone after its client has
/// left. The store keeps such a connection, for at most half the pool, so that
/// callers that give up and retry do not fill the server, and reads go on.
#[tokio::test(flavor = "multi_thread")]
async fn commits_waiting_for_a_lost_standby_do_not_fill_the_server() {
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
    store.config.database.max_connections = 4;
    store.init().await;
    // The store's sessions wait for the standby whatever the role says.
    session(&server.superuser(OLD, "postgres"))
        .await
        .batch_execute(&format!(
            "ALTER ROLE {} SET synchronous_commit = local",
            store.name()
        ))
        .await
        .unwrap();
    let faults = store.faults();
    // Its own loops, which run many times as often as production's.
    let owner = Store::open_with(
        &store.config,
        faults.clone(),
        Arc::new(SystemClock),
        often(),
    )
    .await
    .unwrap();
    until("it is owner-valid", async || owner.hooks().is_owner_valid()).await;
    let writer = caller();
    let create = |name: &str| owner.create_repository(&writer, create_request(name));
    let get = |name: &str| {
        owner.get_repository(
            &CALLER,
            v1::GetRepositoryRequest {
                repository: name.to_owned(),
            },
        )
    };
    create("keyed").await.unwrap();
    // Acknowledged and never keyed, so that showing it reads and commits.
    for _ in 0..3 {
        faults.fail(KeyMatch::Ledger, FailPoint::Put);
    }
    create("unkeyed").await.unwrap_err();
    let admin = session(&server.superuser(OLD, store.name())).await;
    lose_the_standby(&admin).await;

    // No beat's commit is acknowledged either, so the record stays.
    let generation = async || store.record().await["generation"].clone();
    sleep(Duration::from_secs(1)).await;
    let recorded = generation().await;

    // Callers that give up soon, and ask again, over many beat intervals.
    let waiting = async || {
        admin
            .query_one(
                "SELECT count(*) FROM pg_stat_activity
                 WHERE datname = current_database() AND wait_event = 'SyncRep'
                   AND pid NOT IN (SELECT pid FROM pg_locks
                                   WHERE locktype = 'advisory' AND classid = 1380271430
                                     AND objid = 3 AND granted)",
                &[],
            )
            .await
            .unwrap()
            .get::<_, i64>(0)
    };
    for round in 0..16 {
        let soon = Duration::from_millis(300);
        let name = format!("waits-{round}");
        let (created, shown) =
            tokio::join!(timeout(soon, create(&name)), timeout(soon, get("unkeyed")));
        assert!(!matches!(created, Ok(Ok(_))), "{created:?}");
        assert!(!matches!(shown, Ok(Ok(_))), "{shown:?}");
        let waiting = waiting().await;
        // The holder of the lock is the heartbeat's own, which is not counted.
        assert!(
            waiting <= 2,
            "{waiting} server processes wait in round {round}, of a pool of 4"
        );
    }
    assert!(waiting().await > 0, "no write waits");
    assert_eq!(generation().await, recorded);

    timeout(Duration::from_secs(5), get("keyed"))
        .await
        .expect("a read is answered in time")
        .expect("a read is answered");
    let refused = timeout(Duration::from_secs(10), create("late"))
        .await
        .expect("a create does not queue without end")
        .expect_err("the writes' share is held");
    assert_eq!(cause(&refused), "writes_waiting", "{refused:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_waits_2_s_for_a_pooled_connection() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = store_reached_two_ways(&services).await;
    store.config.database.max_connections = 2;
    let peer = store.proxy(None).await;
    let replica = Store::open_with(
        &store.through(&peer),
        store.s3.clone(),
        Arc::new(SystemClock),
        BY_HAND,
    )
    .await
    .unwrap();
    // Both connections are made before the server's answers are lost.
    let (one, other) = tokio::join!(replica.store_info(&CALLER), replica.store_info(&CALLER));
    one.and(other).unwrap();
    peer.deafen();
    let read = || async {
        let started = Instant::now();
        let answer = replica
            .get_repository(
                &CALLER,
                v1::GetRepositoryRequest {
                    repository: "absent".to_owned(),
                },
            )
            .await;
        let answer = answer.expect_err("the server is not heard");
        assert_eq!(answer.code(), tonic::Code::Unavailable, "{answer:?}");
        started.elapsed()
    };

    let (one, two, three) = tokio::join!(read(), read(), read());

    // Two hold the connections until they are given up, and the third waits
    // for one of them.
    let mut waited = [one, two, three];
    waited.sort();
    assert!(waited[0] < Duration::from_secs(5), "waited {waited:?}");
    assert!(waited[1] >= Duration::from_secs(5), "waited {waited:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connection_to_a_silent_peer_gives_up() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::new(&services).await;
    let peer = store.proxy(None).await;
    peer.silence();

    let ended = timeout(
        Duration::from_secs(20),
        reef_store::migrate(&store.through(&peer), &SystemClock),
    )
    .await
    .expect("the startup exchange is bounded")
    .expect_err("no server answered");

    assert!(ended.to_string().contains("no answer"), "{ended}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_migration_waits_for_the_one_ahead_of_it() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::new(&services).await;
    let ahead = store.sql().await;
    // The migration lock, `(0x52454546, 1)`.
    ahead
        .batch_execute("SELECT pg_advisory_lock(1380271430, 1)")
        .await
        .unwrap();
    let config: Config = store.config.clone();
    let behind = tokio::spawn(async move { reef_store::migrate(&config, &SystemClock).await });

    // Longer than any limit on connecting or on a request.
    sleep(Duration::from_secs(21)).await;
    assert!(!behind.is_finished(), "it gave up");
    ahead
        .batch_execute("SELECT pg_advisory_unlock(1380271430, 1)")
        .await
        .unwrap();

    assert_eq!(behind.await.unwrap().unwrap(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_refuses_writes_is_not_used() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let replica = store.owner().await;
    // What a standby answers: connections are made, and write nothing.
    let sql = store.sql().await;
    sql.batch_execute(&format!(
        "ALTER DATABASE {} SET default_transaction_read_only = on",
        store.name()
    ))
    .await
    .unwrap();
    sql.execute(
        "SELECT pg_terminate_backend(pid, 5000) FROM pg_stat_activity WHERE usename = $1",
        &[&store.name()],
    )
    .await
    .unwrap();
    sleep(Duration::from_millis(500)).await;

    assert!(!replica.hooks().poll().await, "polled a read-only server");
    let read = replica
        .get_repository(
            &CALLER,
            v1::GetRepositoryRequest {
                repository: "absent".to_owned(),
            },
        )
        .await
        .expect_err("nothing is read from a read-only server");
    assert_eq!(read.code(), tonic::Code::Unavailable, "{read:?}");

    let config = &store.config;
    let migrated = reef_store::migrate(config, &SystemClock).await.map(drop);
    let initialized = reef_store::init(config, store.s3.clone(), &SystemClock, false)
        .await
        .map(drop);
    let opened = Store::open(
        config,
        store.s3.clone(),
        Arc::new(SystemClock),
        Arc::new(ScopeAuthorizer),
    )
    .await
    .map(drop);
    for (command, refused) in [
        ("migrate", migrated),
        ("init", initialized),
        ("open", opened),
    ] {
        let error = refused.expect_err(command).to_string();
        println!("{command}: {error}");
        assert!(
            error.contains("read-only") && error.contains("standby"),
            "{command}: {error}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_poll_that_runs_out_drops_the_idle_connections() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = store_reached_two_ways(&services).await;
    let peer = store.proxy(None).await;
    let knobs = Knobs {
        poll_limit: Duration::from_secs(1),
        ..BY_HAND
    };
    let replica = Store::open_with(
        &store.through(&peer),
        store.s3.clone(),
        Arc::new(SystemClock),
        knobs,
    )
    .await
    .unwrap();
    // Five reads at once leave five connections idle in the pool.
    let table = store
        .hold("LOCK TABLE repositories IN ACCESS EXCLUSIVE MODE")
        .await;
    let reads = futures::future::join_all((0..5).map(|_| {
        replica.get_repository(
            &CALLER,
            v1::GetRepositoryRequest {
                repository: "absent".to_owned(),
            },
        )
    }));
    let release = async {
        store.until_blocked(5).await;
        table.rollback().await;
    };
    tokio::join!(reads, release);

    peer.cut();

    assert!(
        !replica.hooks().poll().await,
        "a silent connection answered"
    );
    assert!(
        replica.hooks().poll().await,
        "the next poll took another silent connection"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_silent_lock_session_fails_the_beat_before_the_turn_does() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = store_reached_two_ways(&services).await;
    let peer = store.proxy(None).await;
    let knobs = Knobs {
        statement_limit: Duration::from_secs(1),
        ..BY_HAND
    };
    let replica = Store::open_with(
        &store.through(&peer),
        store.s3.clone(),
        Arc::new(SystemClock),
        knobs,
    )
    .await
    .unwrap();
    assert_eq!(replica.hooks().beat().await, "advanced");

    peer.cut();

    let ended = timeout(Duration::from_secs(5), replica.hooks().beat())
        .await
        .expect("the statement gives up, not only the turn");
    assert_eq!(ended, "failed");
    assert_eq!(replica.hooks().beat().await, "advanced");
}

/// Every backend of the store's role, and the one that holds the ownership
/// lock.
async fn backends(store: &TestStore) -> (Vec<i32>, Option<i32>) {
    let sql = store.sql().await;
    let every = sql
        .query(
            "SELECT pid FROM pg_stat_activity WHERE usename = $1 ORDER BY pid",
            &[&store.name()],
        )
        .await
        .unwrap()
        .iter()
        .map(|row| row.get(0))
        .collect();
    let holder = sql
        .query_opt(
            "SELECT pid FROM pg_locks
             WHERE locktype = 'advisory' AND classid = 1380271430 AND objid = 3 AND granted
               AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
            &[],
        )
        .await
        .unwrap()
        .map(|row| row.get(0));
    (every, holder)
}

/// A server the database has left takes connections and answers them, and a
/// dead holder's backend there still has the lock. So a replica that hears the
/// same record for 30 s connects again. The wait is shorter than
/// `idle_session_timeout`, which would close the lock session anyway.
#[tokio::test(flavor = "multi_thread")]
async fn a_quiet_record_reopens_the_lock_session() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let other = store.sql().await;
    other
        .batch_execute("SELECT pg_advisory_lock(1380271430, 3)")
        .await
        .unwrap();
    let clock = Arc::new(ManualClock::default());
    let replica = store.replica_with(store.s3.clone(), clock.clone()).await;
    assert_eq!(replica.hooks().beat().await, "not_holder");
    assert!(replica.hooks().poll().await);
    let (old, _) = backends(&store).await;
    assert_eq!(old.len(), 2, "the lock session and a pooled connection");

    // The record has not been the same for 30 s yet.
    assert!(replica.hooks().poll().await);
    assert_eq!(backends(&store).await.0, old);

    clock.advance(Duration::from_secs(31));
    assert!(replica.hooks().poll().await);

    let closed = until("the old connections close", async || {
        backends(&store)
            .await
            .0
            .iter()
            .all(|pid| !old.contains(pid))
    });
    timeout(Duration::from_secs(10), closed)
        .await
        .expect("sooner than `idle_session_timeout`");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replica_keeps_a_lock_it_holds_while_the_record_is_quiet() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let clock = Arc::new(ManualClock::default());
    let replica = store.replica_with(store.s3.clone(), clock.clone()).await;
    clock.advance(Duration::from_secs(31));
    assert_eq!(replica.hooks().beat().await, "advanced");
    assert!(replica.hooks().poll().await);
    assert!(replica.hooks().is_owner_valid());
    let (kept, holder) = backends(&store).await;
    let holder = holder.expect("the lock is held");

    assert!(replica.hooks().poll().await);
    assert_eq!(backends(&store).await.0, kept);

    clock.advance(Duration::from_secs(31));
    assert!(replica.hooks().poll().await);

    until("the pooled connection closes", async || {
        backends(&store).await.0.len() == 2 && backends(&store).await.0 != kept
    })
    .await;
    assert_eq!(backends(&store).await.1, Some(holder));
}

/// A certificate authority of the test's own, with its certificate as PEM.
struct Authority {
    issuer: rcgen::Issuer<'static, rcgen::KeyPair>,
    pem: String,
}

fn authority(name: &str) -> Authority {
    let mut params = rcgen::CertificateParams::new(Vec::new()).unwrap();
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, name);
    let key = rcgen::KeyPair::generate().unwrap();
    let pem = params.self_signed(&key).unwrap().pem();
    Authority {
        issuer: rcgen::Issuer::new(params, key),
        pem,
    }
}

impl Authority {
    /// A TLS server holding a certificate of this authority for `name`.
    fn server(&self, name: &str) -> tokio_rustls::TlsAcceptor {
        let params = rcgen::CertificateParams::new(vec![name.to_owned()]).unwrap();
        let key = rcgen::KeyPair::generate().unwrap();
        let certificate = params.signed_by(&key, &self.issuer).unwrap();
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![certificate.der().clone()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        )
        .unwrap();
        tokio_rustls::TlsAcceptor::from(Arc::new(config))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_database_is_reached_over_tls_and_only_by_its_certificate() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::new(&services).await;
    store.config.ownership.instance = Some("behind-a-peer".to_owned());
    let dir = tempfile::tempdir().unwrap();
    let (trusted, other) = (authority("trusted"), authority("another"));
    let ca_file = |name: &str, authority: &Authority| {
        let path = dir.path().join(name);
        std::fs::write(&path, &authority.pem).unwrap();
        path
    };
    let trusted_file = ca_file("trusted.pem", &trusted);
    let tls = |peer: &support::proxy::Proxy, ca_file: &std::path::Path| {
        let mut config = store.through(peer);
        config.database.tls = reef_store::config::DatabaseTls::Require;
        config.database.ca_file = Some(ca_file.to_owned());
        config
    };

    let right = store.proxy(Some(trusted.server("localhost"))).await;
    let config = tls(&right, &trusted_file);
    reef_store::init(&config, store.s3.clone(), &SystemClock, true)
        .await
        .unwrap();
    // The pool's connections are TLS as the session's are.
    let replica = Store::open_with(&config, store.s3.clone(), Arc::new(SystemClock), often())
        .await
        .unwrap();
    replica.store_info(&CALLER).await.unwrap();

    let wrong_name = store.proxy(Some(trusted.server("db.example.org"))).await;
    for (refused, why) in [
        (tls(&wrong_name, &trusted_file), "not valid for name"),
        (tls(&right, &ca_file("other.pem", &other)), "UnknownIssuer"),
    ] {
        let error = reef_store::migrate(&refused, &SystemClock)
            .await
            .expect_err("the certificate is not the server's")
            .to_string();
        assert!(error.contains(why), "{error}");
    }
}

/// `call`, on a replica whose database stops answering at the statement that
/// holds `sent`. A server that does not answer enforces none of its own
/// timeouts. With `lease` the replica may write, so it reads to key. Its other
/// connections are closed too, so the same call is then answered.
async fn unanswered<T: std::fmt::Debug>(
    store: &TestStore,
    lease: bool,
    sent: &'static [u8],
    call: impl AsyncFn(&Store) -> Result<T, tonic::Status>,
) {
    let peer = store.proxy(None).await;
    let replica = Store::open_with(
        &store.through(&peer),
        store.s3.clone(),
        Arc::new(SystemClock),
        BY_HAND,
    )
    .await
    .unwrap();
    if lease {
        assert!(replica.hooks().poll().await);
    }
    // Two at once, so that a second connection waits in the pool.
    let (one, other) = tokio::join!(replica.store_info(&CALLER), replica.store_info(&CALLER));
    one.and(other).unwrap();
    peer.deafen_from(sent);
    let asked = Instant::now();
    let answered = timeout(Duration::from_secs(9), call(&replica)).await;
    let status = answered.expect("the read is given up").unwrap_err();
    assert_eq!(status.code(), tonic::Code::Unavailable);
    assert!(
        asked.elapsed() >= Duration::from_secs(6),
        "{} was answered",
        String::from_utf8_lossy(sent)
    );
    drop(
        timeout(Duration::from_secs(5), call(&replica))
            .await
            .expect("a new connection answers"),
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_the_database_never_answers_is_given_up() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = store_reached_two_ways(&services).await;
    let owner = store.owner().await;
    for name in ["behind", "rewritten"] {
        owner
            .create_repository(&CALLER, create_request(name))
            .await
            .unwrap();
    }
    let sql = store.sql().await;
    let id = async |name: &str| {
        sql.query_one("SELECT repo_id FROM repositories WHERE name = $1", &[&name])
            .await
            .unwrap()
            .get::<_, i64>(0)
    };
    // A position past the mark, and a mark the database no longer agrees with.
    add_operations(&sql, id("behind").await, 2, 2, "kept").await;
    sql.execute(
        "UPDATE operations SET id = repeat('ab', 32) WHERE repo_id = $1",
        &[&id("rewritten").await],
    )
    .await
    .unwrap();
    let get = async |replica: &Store, name: &str| {
        replica
            .get_repository(
                &CALLER,
                v1::GetRepositoryRequest {
                    repository: name.to_owned(),
                },
            )
            .await
    };

    tokio::join!(
        unanswered(&store, false, b"FROM repositories", async |replica| {
            get(replica, "behind").await
        }),
        unanswered(
            &store,
            false,
            b"h.log_chain, r.blocked_at",
            async |replica| { get(replica, "behind").await }
        ),
        unanswered(
            &store,
            false,
            b"sequence <= $3 ORDER BY 1",
            async |replica| { get(replica, "behind").await }
        ),
        unanswered(&store, true, b"FOR KEY SHARE", async |replica| {
            get(replica, "behind").await
        }),
        unanswered(&store, false, b"ORDER BY 1 DESC LIMIT", async |replica| {
            get(replica, "rewritten").await
        }),
        unanswered(&store, false, b"retired_at IS NULL", async |replica| {
            replica.store_info(&CALLER).await
        }),
    );
}

/// What is keyed was read by the transaction whose commit is then waited for:
/// read after it, a position would be keyed that no standby has to have.
#[tokio::test(flavor = "multi_thread")]
async fn the_positions_to_key_are_read_before_the_commit() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = store_reached_two_ways(&services).await;
    let owner = store.owner().await;
    owner
        .create_repository(&CALLER, create_request("behind"))
        .await
        .unwrap();
    let sql = store.sql().await;
    let id = sql
        .query_one("SELECT repo_id FROM repositories", &[])
        .await
        .unwrap();
    add_operations(&sql, id.get(0), 2, 2, "unkeyed").await;
    let peer = store.proxy(None).await;
    let replica = Store::open_with(
        &store.through(&peer),
        store.s3.clone(),
        Arc::new(SystemClock),
        BY_HAND,
    )
    .await
    .unwrap();
    assert!(replica.hooks().poll().await);
    // The server runs the read, and the replica never sends what follows it.
    peer.deafen_from(b"sequence <= $3 ORDER BY 1");

    let get = replica.get_repository(
        &CALLER,
        v1::GetRepositoryRequest {
            repository: "behind".to_owned(),
        },
    );
    let mut state = String::new();
    let ((), answered) = tokio::join!(
        until("the positions are read", async || {
            let found = sql
                .query_opt(
                    "SELECT state FROM pg_stat_activity
                     WHERE datname = current_database()
                       AND query LIKE '%sequence <= $3 ORDER BY 1' AND state <> 'active'",
                    &[],
                )
                .await
                .unwrap();
            state = found.map(|row| row.get(0)).unwrap_or_default();
            !state.is_empty()
        }),
        timeout(Duration::from_secs(9), get)
    );
    assert_eq!(state, "idle in transaction");
    answered.expect("the read is given up").unwrap_err();
}

/// A row behind the record says that the server has been left, and every
/// pooled connection was made over the same path to it.
#[tokio::test(flavor = "multi_thread")]
async fn a_row_behind_the_record_closes_the_idle_connections() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let replica = store.owner().await;
    let (one, other) = tokio::join!(replica.store_info(&CALLER), replica.store_info(&CALLER));
    one.and(other).unwrap();
    let sql = store.sql().await;
    // Not the lock holder's session.
    let pooled = async || {
        sql.query_one(
            "SELECT count(*) FROM pg_stat_activity
             WHERE datname = current_database() AND application_name = 'reef-store'
               AND pid NOT IN (SELECT pid FROM pg_locks
                               WHERE locktype = 'advisory' AND classid = 1380271430
                                 AND objid = 3 AND granted)",
            &[],
        )
        .await
        .unwrap()
        .get::<_, i64>(0)
    };
    assert!(pooled().await >= 2);

    let mut record = store.record().await;
    let generation = record["generation"].as_u64().unwrap();
    record["generation"] = (generation + 10).into();
    let body = serde_json::to_vec(&record).unwrap().into();
    store
        .client()
        .put(&store.key("meta/owner"), body, Condition::None)
        .await
        .unwrap();
    assert!(replica.hooks().poll().await);

    until("they are closed", async || pooled().await == 0).await;
}
