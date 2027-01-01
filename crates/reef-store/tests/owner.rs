//! The ownership fence against Postgres and an S3 server (ADR 0129 decision 8
//! and its amendment).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    reason = "test helpers outside #[test] fns: a panic is the failure report, and a skip is said on stdout"
)]

mod support;

use std::io::Write;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hyper::body::Bytes;
use reef_store::Store;
use reef_store::bucket::fault::{FailPoint, KeyMatch};
use reef_store::bucket::{Bucket, BucketError, Condition, Key, List, ListPage, Put};
use reef_store::clock::SystemClock;
use reef_store::testing::{Knobs, ManualClock};
use support::TestServices;
use support::postgres::{OLD, Servers, session};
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
/// does, and waits for its backend to exit.
async fn end_lock_session(store: &TestStore) {
    let sql = store.sql().await;
    for pid in holders(store).await {
        sql.execute("SELECT pg_terminate_backend($1, 5000)", &[&pid])
            .await
            .unwrap();
    }
}

/// Waits until a beat has committed a generation whose PUT has not landed.
async fn until_row_is_ahead(store: &TestStore) {
    until("a beat's commit", async || {
        let record = store.record().await["generation"].as_i64().unwrap();
        store.generation().await > record
    })
    .await;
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
    let first = store.generation().await;
    timeout(Duration::from_secs(10), async {
        while store.generation().await < first + 5 {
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
    .expect("the generation advances and both replicas hear of it");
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
async fn a_replica_writes_only_with_a_lease() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let holder = store.replica().await;
    let other = store.replica().await;
    refused(&holder, "a").await;
    assert_eq!(holder.hooks().beat().await, "advanced");
    create(&holder, "a").await.unwrap();
    // A replica's lease comes from a GET of its own.
    refused(&other, "b").await;
    assert!(other.hooks().poll().await);
    create(&other, "b").await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lease_ends_30_s_after_its_get() {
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
    assert!(replica.hooks().poll().await);
    create(&replica, "b").await.unwrap();
}

/// A GET that takes 25 s leaves 5 s of the lease it gives.
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_get_gives_what_is_left_of_30_s() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let faults = store.faults();
    let clock = Arc::new(ManualClock::default());
    let replica = store.replica_with(faults.clone(), clock.clone()).await;
    faults.fail(KeyMatch::Meta, FailPoint::Stall(Duration::from_secs(2)));
    let hooks = replica.hooks();

    let (polled, ()) = tokio::join!(hooks.poll(), async {
        sleep(Duration::from_millis(500)).await;
        clock.advance(Duration::from_secs(25));
    });

    assert!(polled);
    assert!(replica.hooks().is_owner_valid());
    clock.advance(Duration::from_secs(6));
    assert!(!replica.hooks().is_owner_valid());
}

/// Neither a poll's read of the row nor a beat's commit gives a lease, however
/// late it is: only the GET before them, from when it was sent.
#[tokio::test(flavor = "multi_thread")]
async fn no_read_of_postgres_makes_a_replica_valid() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let clock = Arc::new(ManualClock::default());
    let replica = store.replica_with(store.s3.clone(), clock.clone()).await;
    let hooks = replica.hooks();

    let table = store
        .hold("LOCK TABLE store_meta IN ACCESS EXCLUSIVE MODE")
        .await;
    let (polled, ()) = tokio::join!(hooks.poll(), async {
        store.until_blocked(1).await;
        clock.advance(Duration::from_secs(31));
        table.rollback().await;
    });
    assert!(polled, "the row was read");
    assert!(!replica.hooks().is_owner_valid(), "after a poll");

    let row = store.hold("SELECT 1 FROM store_meta FOR UPDATE").await;
    let (ended, ()) = tokio::join!(hooks.beat(), async {
        store.until_blocked(1).await;
        clock.advance(Duration::from_secs(31));
        row.rollback().await;
    });
    assert_eq!(ended, "advanced", "the row was committed");
    assert!(!replica.hooks().is_owner_valid(), "after a beat");
}

/// The log lines a test's own thread has warned in.
#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<u8>>>);

impl Warnings {
    /// Collects from now until the guard is dropped.
    fn collect(&self) -> tracing::subscriber::DefaultGuard {
        let into = self.clone();
        tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::WARN)
                .with_writer(move || into.clone())
                .finish(),
        )
    }

    fn take(&self) -> String {
        String::from_utf8(std::mem::take(&mut self.0.lock().unwrap())).unwrap()
    }
}

impl Write for Warnings {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A replica that loses the record says why, once, however many polls and beats
/// find it so.
#[tokio::test]
async fn a_record_that_gives_no_lease_is_logged_once_for_each_change() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let warnings = Warnings::default();
    let _collecting = warnings.collect();
    let replica = store.replica().await;
    let hooks = replica.hooks();
    assert_eq!(hooks.beat().await, "advanced");
    let mut theirs = store.record().await;
    theirs["owner_id"] = "77".repeat(16).into();
    theirs["identity"]["database_oid"] = 1.into();

    for (record, said) in [
        (Some(theirs), "names another database"),
        (None, "missing from the bucket"),
        (Some("no record".into()), "cannot be read"),
    ] {
        match record {
            Some(record) => write_record(&store, &record).await,
            None => store
                .client()
                .delete(&store.key("meta/owner"))
                .await
                .unwrap(),
        }
        warnings.take();
        for _ in 0..3 {
            assert!(hooks.poll().await);
            assert_eq!(hooks.beat().await, "not_owner");
        }
        let log = warnings.take();
        assert_eq!(log.lines().count(), 1, "{log}");
        assert!(log.contains(said), "{log}");
    }
}

/// A renewed lease with a row that could not be read is not reported as a lease
/// that was not renewed.
#[tokio::test]
async fn a_row_that_cannot_be_read_is_not_logged_as_a_lease_not_renewed() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let warnings = Warnings::default();
    let _collecting = warnings.collect();
    let replica = store.replica().await;
    store
        .sql()
        .await
        .batch_execute("ALTER TABLE store_meta RENAME TO store_meta_elsewhere")
        .await
        .unwrap();

    assert!(!replica.hooks().poll().await);

    let log = warnings.take();
    assert!(
        log.contains("the database's row could not be read"),
        "{log}"
    );
    assert!(!log.contains("was not renewed"), "{log}");
    assert!(replica.hooks().is_owner_valid());
}

/// How a database is copied into its own name.
#[derive(Clone, Copy)]
enum CopiedBy {
    /// Copied beside it, and the two renamed.
    Rename,
    /// Dumped, and restored into a new database of its name.
    Dump,
}

/// Ends `database`'s sessions and renames it, as an operator has to.
async fn rename(admin: &tokio_postgres::Client, from: &str, to: &str) {
    end_sessions(admin, from).await;
    admin
        .batch_execute(&format!("ALTER DATABASE {from} RENAME TO {to}"))
        .await
        .unwrap();
}

async fn end_sessions(admin: &tokio_postgres::Client, database: &str) {
    admin
        .execute(
            "SELECT pg_terminate_backend(pid, 5000) FROM pg_stat_activity WHERE datname = $1",
            &[&database],
        )
        .await
        .unwrap();
}

/// Puts a copy of the database `name` under that name, and leaves the original
/// as `{name}_original`.
async fn copy_into_place(
    by: CopiedBy,
    server: &Servers,
    admin: &tokio_postgres::Client,
    name: &str,
) {
    let original = format!("{name}_original");
    match by {
        CopiedBy::Rename => {
            end_sessions(admin, name).await;
            admin
                .batch_execute(&format!(
                    "CREATE DATABASE {name}_copy TEMPLATE {name} OWNER {name}"
                ))
                .await
                .unwrap();
            rename(admin, name, &original).await;
            rename(admin, &format!("{name}_copy"), name).await;
        }
        CopiedBy::Dump => {
            rename(admin, name, &original).await;
            admin
                .batch_execute(&format!("CREATE DATABASE {name} OWNER {name}"))
                .await
                .unwrap();
            let dump = server.dir().join("dump.sql");
            let run = |program: &str, database: &str, extra: &[&str]| {
                let done = server
                    .command(program, OLD)
                    .args(["-d", database, "-f"])
                    .arg(&dump)
                    .args(extra)
                    .output()
                    .unwrap();
                let said = String::from_utf8_lossy(&done.stderr);
                assert!(done.status.success(), "{program}: {said}");
            };
            run("pg_dump", &original, &[]);
            run("psql", name, &["--set=ON_ERROR_STOP=1"]);
        }
    }
}

/// A replica runs while its database is copied into its name, and a second
/// one starts on the original. Both are one database by address, and the copy
/// holds the record's row: only what each database says of itself differs.
async fn only_the_database_the_record_names_writes(by: CopiedBy) {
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
    // Its server, which holds every database made here, goes with it.
    store.leave_database();
    store.config.ownership.instance = Some("production".to_owned());
    store.init().await;
    let warnings = Warnings::default();
    let _collecting = warnings.collect();
    let running = store.owner().await;
    create(&running, "a").await.unwrap();
    let name = store.name().to_owned();
    let original = format!("{name}_original");
    let admin = session(&server.superuser(OLD, "postgres")).await;
    copy_into_place(by, &server, &admin, &name).await;
    let on_the_original = Store::open_with(
        &store.over_database(&original),
        store.s3.clone(),
        Arc::new(SystemClock),
        BY_HAND,
    )
    .await
    .unwrap();

    warnings.take();
    running.hooks().poll().await;
    assert!(on_the_original.hooks().poll().await);
    // The one that reaches the copy beats first.
    assert_eq!(running.hooks().beat().await, "not_owner");
    assert_eq!(on_the_original.hooks().beat().await, "advanced");
    for _ in 0..2 {
        assert!(running.hooks().poll().await);
        assert!(on_the_original.hooks().poll().await);
        refused(&running, "b").await;
        assert_eq!(running.hooks().beat().await, "not_owner");
    }
    create(&on_the_original, "c").await.unwrap();
    let log = warnings.take();
    let said = log
        .lines()
        .filter(|line| line.contains("not the one this replica was started on"));
    assert_eq!(said.count(), 1, "{log}");

    // The name reaches the replica's own database again.
    drop(on_the_original);
    rename(&admin, &name, &format!("{name}_left")).await;
    rename(&admin, &original, &name).await;
    until("it reaches its own database again", async || {
        running.hooks().poll().await;
        create(&running, "d").await.is_ok()
    })
    .await;
}

#[tokio::test]
async fn a_copy_renamed_into_place_does_not_write() {
    only_the_database_the_record_names_writes(CopiedBy::Rename).await;
}

#[tokio::test]
async fn a_dump_restored_under_the_same_name_does_not_write() {
    only_the_database_the_record_names_writes(CopiedBy::Dump).await;
}

/// An `init` stopped while it waited for its standby leaves a row that only the
/// primary has. A record made from it would be refused for good once a standby
/// without the row was promoted.
#[tokio::test]
async fn init_writes_the_record_only_once_the_standby_has_the_row() {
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
    store.leave_database();
    reef_store::migrate(&store.config, &SystemClock)
        .await
        .unwrap();
    let admin = session(&server.superuser(OLD, "postgres")).await;
    // A standby that never answers. The role would have `init` not wait for it.
    for statement in [
        &format!("ALTER ROLE {} SET synchronous_commit = local", store.name()),
        "ALTER SYSTEM SET synchronous_standby_names = 'absent'",
        "SELECT pg_reload_conf()",
    ] {
        admin.batch_execute(statement).await.unwrap();
    }
    let init = || reef_store::init(&store.config, store.s3.clone(), &SystemClock, true);
    let waiting = async || {
        let mut found = Vec::new();
        until("a commit waits for the standby", async || {
            found = admin
                .query(
                    "SELECT pid FROM pg_stat_activity WHERE wait_event = 'SyncRep'",
                    &[],
                )
                .await
                .unwrap();
            !found.is_empty()
        })
        .await;
        found[0].get::<_, i32>(0)
    };
    let meta = async || {
        let mut found = Vec::new();
        for key in ["meta/owner", "meta/epoch"] {
            let head = store.client().head(&store.key(key)).await.unwrap();
            found.push(head.is_some());
        }
        found
    };

    let (stopped, ()) = tokio::join!(init(), async {
        let pid = waiting().await;
        admin
            .execute("SELECT pg_terminate_backend($1)", &[&pid])
            .await
            .unwrap();
    });
    stopped.unwrap_err();
    let rows = store.sql().await;
    let rows = rows.query_one("SELECT count(*) FROM store_meta", &[]).await;
    assert_eq!(rows.unwrap().get::<_, i64>(0), 1, "the row is visible");

    let (finished, ()) = tokio::join!(init(), async {
        waiting().await;
        assert_eq!(meta().await, [false, false]);
        for statement in [
            "ALTER SYSTEM RESET synchronous_standby_names",
            "SELECT pg_reload_conf()",
        ] {
            admin.batch_execute(statement).await.unwrap();
        }
    });
    finished.unwrap();
    assert_eq!(meta().await, [true, true]);
}

/// The takeover's PUT, as far as the old owner sees it. A replica that has not
/// heard of it writes until its lease ends, which the takeover waits out.
#[tokio::test(flavor = "multi_thread")]
async fn a_takeover_ends_the_old_owner_in_30_s() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let clock = Arc::new(ManualClock::default());
    let deaf = store.replica_with(store.s3.clone(), clock.clone()).await;
    let hears = store.replica().await;
    assert_eq!(deaf.hooks().beat().await, "advanced");
    assert!(hears.hooks().poll().await);

    let mut taken = store.record().await;
    taken["owner_id"] = "77".repeat(16).into();
    taken["identity"]["database_oid"] = 1.into();
    write_record(&store, &taken).await;

    create(&deaf, "a").await.unwrap();
    assert!(hears.hooks().poll().await);
    refused(&hears, "b").await;
    clock.advance(Duration::from_secs(30));
    refused(&deaf, "c").await;
    assert!(deaf.hooks().poll().await);
    refused(&deaf, "d").await;
}

/// A replica's lease is of the record before the holder's last beats, and the
/// row it reads is ahead of that record.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_between_a_beat_and_the_next_poll_is_accepted() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let holder = store.owner().await;
    let other = store.replica().await;
    assert!(other.hooks().poll().await);
    assert_eq!(holder.hooks().beat().await, "advanced");
    create(&other, "a").await.unwrap();
    assert_eq!(holder.hooks().beat().await, "advanced");
    assert_eq!(holder.hooks().beat().await, "advanced");
    create(&other, "b").await.unwrap();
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

/// A connection to an old server is closed, not returned to the pool, and the
/// call is tried once more on a new one.
#[tokio::test(flavor = "multi_thread")]
async fn a_row_that_does_not_cover_is_retried_on_a_new_connection() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let owner = store.owner().await;
    // From here on the first session to read `store_meta` is, for as long as
    // it lasts, on a server one beat behind.
    store
        .sql()
        .await
        .batch_execute(&format!(
            "ALTER TABLE store_meta RENAME TO store_meta_now;
             CREATE SEQUENCE reads;
             CREATE SEQUENCE old_server;
             CREATE FUNCTION behind() RETURNS bigint LANGUAGE plpgsql SECURITY DEFINER AS
                 $$ BEGIN
                        IF nextval('reads') = 1 THEN
                            PERFORM setval('old_server', pg_backend_pid());
                        END IF;
                        RETURN (SELECT (last_value = pg_backend_pid())::int FROM old_server);
                    END $$;
             CREATE VIEW store_meta AS
                 SELECT id, store_id, owner_id, owner_generation - behind() AS owner_generation,
                        owner_write_id, epoch
                 FROM store_meta_now;
             GRANT SELECT ON store_meta TO {};",
            store.name()
        ))
        .await
        .unwrap();

    create(&owner, "a").await.unwrap();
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
    // It never took the lock.
    assert_eq!(holders(&store).await, Vec::<i32>::new());
    assert_eq!(store.record().await["generation"], generation);
    // It still serves what production showed.
    let shown = restored
        .get_repository(
            &caller(),
            reef_api::store::v1::GetRepositoryRequest {
                repository: "a".to_owned(),
            },
        )
        .await
        .unwrap();
    assert_eq!(shown.repository.unwrap().head_sequence, 1);

    drop(restored);
    admin
        .batch_execute(&format!("DROP DATABASE {copy} WITH (FORCE)"))
        .await
        .unwrap();
}

/// The commit landed and its answer did not, so no PUT followed. The next beat
/// sends the write the database committed.
#[tokio::test(flavor = "multi_thread")]
async fn a_beat_put_again_after_a_lost_commit_answer_keeps_its_write_id() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::new(&services).await;
    store.config.ownership.instance = Some("behind-a-peer".to_owned());
    store.init().await;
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
    let before = store.generation().await;
    peer.deafen_from(b"COMMIT\0");
    assert_eq!(replica.hooks().beat().await, "failed");
    assert_eq!(store.generation().await, before + 1, "the commit landed");
    assert_eq!(store.record().await["generation"], before, "and no PUT");
    let committed = store.write_id().await;
    // The peer keeps the server's end of the deaf session, and its lock.
    end_lock_session(&store).await;

    assert_eq!(replica.hooks().beat().await, "advanced");

    let record = store.record().await;
    assert_eq!(record["generation"], before + 1);
    assert_eq!(record["write_id"], committed.as_str());
}

/// The old holder's PUT is still on its way when its session goes, and the new
/// holder reads the record before it lands: both send the same write.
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
    let before = store.generation().await;
    old_faults.fail(RECORD_PUT, FailPoint::Stall(Duration::from_secs(1)));
    new_faults.fail(RECORD_PUT, FailPoint::Stall(Duration::from_secs(3)));
    let (old_hooks, new_hooks) = (old.hooks(), new.hooks());
    let (old_ended, new_ended) = tokio::join!(old_hooks.beat(), async {
        until_row_is_ahead(&store).await;
        end_lock_session(&store).await;
        new_hooks.beat().await
    });
    assert_eq!((old_ended, new_ended), ("advanced", "advanced"));
    assert_eq!(store.generation().await, before + 1);
    assert_eq!(store.record().await["generation"], before + 1);
    assert_eq!(new.hooks().beat().await, "advanced");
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

    let before = store.generation().await;
    assert_eq!(replica.hooks().beat().await, "advanced");
    assert_eq!(store.generation().await, before + 1);
}

/// The row is then two beats ahead of the record.
#[tokio::test(flavor = "multi_thread")]
async fn an_older_record_an_operator_restored_is_written_again() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let replica = store.replica().await;
    assert_eq!(replica.hooks().beat().await, "advanced");
    let copy = store.record().await;
    for _ in 0..2 {
        assert_eq!(replica.hooks().beat().await, "advanced");
    }
    write_record(&store, &copy).await;
    let before = store.generation().await;

    assert_eq!(replica.hooks().beat().await, "advanced");

    assert_eq!(store.generation().await, before + 1);
    assert_eq!(store.record().await["generation"], before + 1);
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
    let before = store.generation().await;
    faults.fail(RECORD_PUT, FailPoint::Stall(Duration::from_secs(1)));
    let hooks = replica.hooks();

    let (ended, foreign) = tokio::join!(hooks.beat(), async {
        until_row_is_ahead(&store).await;
        let mut foreign = store.record().await;
        foreign["owner_id"] = "ff".repeat(16).into();
        write_record(&store, &foreign).await;
        foreign
    });

    assert_eq!(ended, "failed");
    assert_eq!(store.record().await, foreign, "the PUT needs its ETag");
    assert_eq!(store.generation().await, before + 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn no_put_follows_a_commit_that_failed() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let replica = store.replica().await;
    let record = store.record().await;
    let before = store.generation().await;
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
    assert_eq!(store.generation().await, before);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_commit_leaves_a_row_that_moved_since_it_was_read() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let replica = store.replica().await;
    let record = store.record().await;
    // Another holder's whole commit, then another write of the same generation.
    for moved in [
        format!(
            "UPDATE store_meta SET owner_generation = owner_generation + 1,
                 owner_write_id = decode('{}', 'hex')",
            "ab".repeat(16)
        ),
        format!(
            "UPDATE store_meta SET owner_write_id = decode('{}', 'hex')",
            "cd".repeat(16)
        ),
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
    }
    assert_eq!(store.write_id().await, "cd".repeat(16));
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

    // Postgres ends a closed session in its own time. Well inside the 20 s
    // after which it would end an idle one by itself.
    timeout(
        Duration::from_secs(5),
        until("the lock is released", async || {
            holders(&store).await.is_empty()
        }),
    )
    .await
    .expect("the lock's session is closed");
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

/// When a read of the ownership record started, or a write of it ended.
#[derive(Clone, Copy)]
enum Record {
    Read(Instant),
    Written(Instant),
}

/// A bucket that notes what the heartbeat does to the ownership record.
struct Noted {
    inner: Arc<dyn Bucket>,
    record: Mutex<Vec<Record>>,
}

impl Noted {
    fn note(&self, key: &Key, what: fn(Instant) -> Record) {
        if key.as_str().ends_with("meta/owner") {
            self.record.lock().unwrap().push(what(Instant::now()));
        }
    }

    /// From the end of the second write to the next read.
    fn after_second_write(&self) -> Option<Duration> {
        let record = self.record.lock().unwrap();
        let mut writes = 0;
        let mut written = None;
        for what in record.iter() {
            match *what {
                Record::Written(at) => {
                    writes += 1;
                    if writes == 2 {
                        written = Some(at);
                    }
                }
                Record::Read(at) => {
                    if let Some(written) = written {
                        return Some(at - written);
                    }
                }
            }
        }
        None
    }
}

#[async_trait]
impl Bucket for Noted {
    async fn put(&self, key: &Key, bytes: Bytes, condition: Condition) -> Result<Put, BucketError> {
        let put = self.inner.put(key, bytes, condition).await?;
        self.note(key, Record::Written);
        Ok(put)
    }

    async fn get(
        &self,
        key: &Key,
        range: Option<Range<u64>>,
    ) -> Result<Option<(Bytes, String)>, BucketError> {
        self.note(key, Record::Read);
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

/// A record unchanged for 30 s makes every replica connect again, so a slow
/// PUT must not also push the next beat back.
#[tokio::test(flavor = "multi_thread")]
async fn the_next_beat_is_counted_from_the_start_of_the_last() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let beat = Duration::from_secs(2);
    let faults = store.faults();
    for _ in 0..10 {
        faults.fail(RECORD_PUT, FailPoint::Stall(beat));
    }
    let bucket = Arc::new(Noted {
        inner: faults,
        record: Mutex::default(),
    });
    let knobs = Knobs {
        beat,
        // So that only a beat reads the record once the loops are running.
        poll: Duration::from_hours(1),
        background: true,
        ..BY_HAND
    };
    let _replica = Store::open_with(&store.config, bucket.clone(), Arc::new(SystemClock), knobs)
        .await
        .unwrap();
    until("a beat after the second write", async || {
        bucket.after_second_write().is_some()
    })
    .await;

    // The write stalled for a whole beat, so the next one is due as it
    // returns, with nothing in between to wait for. Counted from the end of
    // the write it would be at least a beat later.
    let gap = bucket.after_second_write().unwrap();
    assert!(gap < beat, "{gap:?}");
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
