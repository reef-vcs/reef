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
use std::time::Duration;

use reef_api::store::v1;
use reef_store::Store;
use reef_store::clock::SystemClock;
use reef_store::config::Config;
use reef_store::testing::{Knobs, ManualClock};
use tokio::time::{Instant, sleep, timeout};

use support::TestServices;
use support::store::{TestStore, caller, create_request};

/// Loops that run often, with short limits on a turn and a poll.
fn often() -> Knobs {
    Knobs {
        beat: Duration::from_millis(200),
        retry: Duration::from_millis(100),
        poll: Duration::from_millis(200),
        background: true,
        turn_limit: Duration::from_secs(3),
        poll_limit: Duration::from_secs(2),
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

/// Waits until `done` answers true.
async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done().await {
        assert!(Instant::now() < deadline, "{what}: not within 30 s");
        sleep(Duration::from_millis(50)).await;
    }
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

/// The backends of this store's replicas that wait for no request.
async fn idle_backends(store: &TestStore) -> Vec<i32> {
    store
        .sql()
        .await
        .query(
            "SELECT pid FROM pg_stat_activity
             WHERE usename = $1 AND application_name = 'reef-store' AND state = 'idle'
             ORDER BY pid",
            &[&store.name()],
        )
        .await
        .unwrap()
        .iter()
        .map(|row| row.get(0))
        .collect()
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
    // The commit itself waits, as it does for a synchronous standby: no timeout
    // of the pool's ends it.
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

    // A connection that was answered goes back to the pool.
    let before = idle_backends(&store).await;
    for _ in 0..3 {
        read().await.expect_err("nothing is named `absent`");
    }
    assert_eq!(idle_backends(&store).await, before);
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
