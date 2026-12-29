//! What a replica does when Postgres stops answering it, and how it verifies
//! the server it reaches (ADR 0129 decisions 3 and 13).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    reason = "test helpers outside #[test] fns: a panic is the failure report, and a skip is said on stdout"
)]

mod support;

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use reef_api::store::v1;
use reef_store::Store;
use reef_store::clock::SystemClock;
use reef_store::config::Config;
use reef_store::testing::{Knobs, ManualClock};
use tokio::time::{Instant, sleep, timeout};

use support::TestServices;
use support::store::{BY_HAND, TestStore, caller, create_request, until};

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
    let before = store.generation().await.0;
    until("the generation advances", async || {
        store.generation().await.0 > before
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

async fn commit_waits(sql: &tokio_postgres::Client, store: &TestStore) -> bool {
    sql.query_opt(
        "SELECT 1 FROM pg_stat_activity
         WHERE usename = $1 AND wait_event = 'advisory' AND query = 'COMMIT'",
        &[&store.name()],
    )
    .await
    .unwrap()
    .is_some()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_create_leaves_no_connection_in_the_pool() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::new(&services).await;
    store.config.database.max_connections = 1;
    store.init().await;
    let owner = store.owner().await;
    let sql = hold_commits(&store).await;

    let create = timeout(
        Duration::from_secs(2),
        owner.create_repository(&caller(), create_request("held")),
    )
    .await;
    assert!(create.is_err(), "the commit was not held: {create:?}");
    let waiting: String = sql
        .query_one(
            "SELECT query FROM pg_stat_activity WHERE usename = $1 AND wait_event = 'advisory'",
            &[&store.name()],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(waiting, "COMMIT");

    let read = || {
        owner.get_repository(v1::GetRepositoryRequest {
            repository: "absent".to_owned(),
        })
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
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_waits_2_s_for_a_pooled_connection() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::new(&services).await;
    store.config.database.max_connections = 1;
    store.init().await;
    let owner = store.owner().await;
    let sql = hold_commits(&store).await;
    let writer = caller();
    let held = owner.create_repository(&writer, create_request("held"));
    let second = async {
        until("the create holds the only connection", async || {
            commit_waits(&sql, &store).await
        })
        .await;
        let started = Instant::now();
        let answer = owner
            .get_repository(v1::GetRepositoryRequest {
                repository: "absent".to_owned(),
            })
            .await;
        (started.elapsed(), answer)
    };

    let (waited, answer) = tokio::select! {
        created = held => panic!("the commit was not held: {created:?}"),
        second = second => second,
    };

    let answer = answer.expect_err("there is no connection to answer with");
    assert_eq!(answer.code(), tonic::Code::Unavailable, "{answer:?}");
    assert!(waited < Duration::from_secs(5), "waited {waited:?}");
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
        .get_repository(v1::GetRepositoryRequest {
            repository: "absent".to_owned(),
        })
        .await
        .expect_err("nothing is read from a read-only server");
    assert_eq!(read.code(), tonic::Code::Unavailable, "{read:?}");

    let config = &store.config;
    let migrated = reef_store::migrate(config, &SystemClock).await.map(drop);
    let initialized = reef_store::init(config, store.s3.clone(), &SystemClock, false)
        .await
        .map(drop);
    let opened = Store::open(config, store.s3.clone(), Arc::new(SystemClock))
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
        replica.get_repository(v1::GetRepositoryRequest {
            repository: "absent".to_owned(),
        })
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

#[tokio::test(flavor = "multi_thread")]
async fn a_lock_session_whose_answers_are_lost_is_ended_by_the_next() {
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

    // The server runs the next statement and keeps the session, and its lock.
    peer.deafen();

    assert_eq!(replica.hooks().beat().await, "failed");
    assert_eq!(replica.hooks().beat().await, "advanced");
}

/// Makes every commit that writes `store_meta` wait, as it does for a
/// synchronous standby, until the session returned lets it go.
async fn hold_fence_commits(store: &TestStore) -> tokio_postgres::Client {
    let sql = store.sql().await;
    sql.batch_execute(
        "CREATE FUNCTION hold_fence_commit() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN
                    PERFORM set_config('lock_timeout', '0', true);
                    PERFORM pg_advisory_xact_lock(1, 2);
                    RETURN NULL;
                END $$;
         CREATE CONSTRAINT TRIGGER hold_fence_commit AFTER UPDATE ON store_meta
             DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION hold_fence_commit();
         SELECT pg_advisory_lock(1, 2);",
    )
    .await
    .unwrap();
    sql
}

/// The state of backend `pid`, if it is still there.
async fn state_of(sql: &tokio_postgres::Client, pid: i32) -> Option<String> {
    sql.query_opt("SELECT state FROM pg_stat_activity WHERE pid = $1", &[&pid])
        .await
        .unwrap()
        .map(|row| row.get(0))
}

/// A commit that waits on a standby has happened here, so ending its session
/// would cut the wait short. The next beat leaves it, and a later one, which
/// finds it idle and still holding the lock, ends it.
#[tokio::test(flavor = "multi_thread")]
async fn a_busy_lock_session_is_left_to_finish_and_ended_once_it_has() {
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
    let sql = hold_fence_commits(&store).await;
    let hooks = replica.hooks();
    let (ended, ()) = tokio::join!(hooks.beat(), async {
        until("the commit waits", async || {
            commit_waits(&sql, &store).await
        })
        .await;
        peer.deafen();
    });
    assert_eq!(ended, "failed");
    let busy: i32 = sql
        .query_one(
            "SELECT pid FROM pg_stat_activity
             WHERE usename = $1 AND wait_event = 'advisory' AND query = 'COMMIT'",
            &[&store.name()],
        )
        .await
        .unwrap()
        .get(0);

    assert_eq!(replica.hooks().beat().await, "not_holder");
    assert_eq!(state_of(&sql, busy).await.as_deref(), Some("active"));

    sql.batch_execute(
        "SELECT pg_advisory_unlock(1, 2); DROP TRIGGER hold_fence_commit ON store_meta",
    )
    .await
    .unwrap();
    until("the commit returns", async || {
        state_of(&sql, busy).await.as_deref() == Some("idle")
    })
    .await;
    assert_eq!(replica.hooks().beat().await, "advanced");
}

/// A process id comes round again, so the time the backend started tells the
/// one that held the lock from a later one.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_backend_that_held_the_lock_is_ended() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let bystander = store.as_the_store().await;
    let row = bystander
        .query_one(
            "SELECT pid, backend_start FROM pg_stat_activity WHERE pid = pg_backend_pid()",
            &[],
        )
        .await
        .unwrap();
    let (pid, started): (i32, SystemTime) = (row.get(0), row.get(1));

    let first = store.replica().await;
    first
        .hooks()
        .give_up_backend(pid, started - Duration::from_secs(1))
        .await;
    assert_eq!(first.hooks().beat().await, "advanced");
    bystander
        .simple_query("SELECT 1")
        .await
        .expect("a backend with another start time is not ended");

    let second = store.replica().await;
    second.hooks().give_up_backend(pid, started).await;
    assert_eq!(second.hooks().beat().await, "not_holder");
    until("the backend named is ended", async || {
        bystander.simple_query("SELECT 1").await.is_err()
    })
    .await;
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

/// A server the database has left takes connections and answers them, so a
/// replica that may not write cannot tell it is on one: it connects again.
#[tokio::test(flavor = "multi_thread")]
async fn a_replica_that_may_not_write_connects_again_at_a_poll() {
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

    // It has only just started: it has had no time to see an advance.
    assert!(replica.hooks().poll().await);
    assert_eq!(backends(&store).await.0, old);

    clock.advance(Duration::from_secs(31));
    assert!(replica.hooks().poll().await);

    until("the old connections close", async || {
        backends(&store)
            .await
            .0
            .iter()
            .all(|pid| !old.contains(pid))
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replica_keeps_a_lock_it_holds_and_the_connections_it_may_write_on() {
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
    assert!(!replica.hooks().is_owner_valid());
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
    replica.store_info().await.unwrap();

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
