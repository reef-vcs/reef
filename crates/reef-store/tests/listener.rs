//! The store's listener, over TLS: whose key it presents, where it listens,
//! what it asks of the authorizer, and how long it waits (ADR 0129 decisions
//! 11 to 13).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    reason = "test helpers outside #[test] fns: a panic is the failure report, and a skip is said on stdout"
)]

mod support;

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reef_api::store::auth::{AuthError, Authorizer, Caller, Resource, Role, Scope};
use reef_api::v1::Access;
use reef_client::remote::{RemoteUrl, tls_connect};
use reef_store::clock::SystemClock;
use reef_store::config::Config;
use reef_store::testing::{ManualClock, Timings};
use reef_store::{Seams, Server, ServerHandle, StartError};
use reef_store_core::errors::repository_not_found;
use reef_store_core::repository::name_taken;
use reef_store_testing::conformance::Control as _;
use support::TestServices;
use support::balancer::{self, Balancer};
use support::client;
use support::control::ServerControl;
use support::http2;
use support::serve::Served;
use support::store::{BY_HAND, TestStore, until};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::time::{Instant, sleep, timeout};
use tonic::transport::Channel;

async fn serve(config: &Config, seams: Seams) -> ServerHandle {
    let server = Server::start(config, seams).await.unwrap();
    // The lease, without which nothing is created.
    server.store().hooks().poll().await;
    server
}

/// Two replicas, and the next start of one, present one key, which the
/// database holds sealed.
#[tokio::test(flavor = "multi_thread")]
async fn a_generated_identity_is_shared_by_replicas() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let (one, other) = tokio::join!(
        serve(&store.config, Seams::default()),
        serve(&store.config, Seams::default())
    );
    let pin = one.pin();
    assert!(pin.starts_with("sha256:"), "{pin}");
    assert_eq!(other.pin(), pin);
    assert_eq!(reef_store::pin(&store.config).await.unwrap(), pin);
    let token = client::token(&store.config, Scope::Read).await;
    for server in [&one, &other] {
        server_reads_the_token(server, &token).await;
        let channel = client::connect(server.api_addr(), &pin).await.unwrap();
        client::store_info(&channel, &token).await.unwrap();
    }
    let wrong = format!("sha256:{}", "0".repeat(64));
    client::connect(one.api_addr(), &wrong)
        .await
        .expect_err("another key");
    one.shutdown().await;
    other.shutdown().await;
    assert_eq!(serve(&store.config, Seams::default()).await.pin(), pin);
}

/// Refused before anything is opened, so this needs no service: the database
/// and the bucket the configuration names are not there.
#[tokio::test]
async fn a_listen_name_with_no_address_is_refused() {
    let mut config = Config::default();
    "postgresql://reef@127.0.0.1:1/reef".clone_into(&mut config.database.url);
    "https://s3.example.com".clone_into(&mut config.bucket.endpoint);
    "reef".clone_into(&mut config.bucket.name);
    config.bucket.access_key_id_file = "/nonexistent/id".into();
    config.bucket.secret_access_key_file = "/nonexistent/key".into();
    "store.example:7470".clone_into(&mut config.listen.address);
    let seams = Seams::default().with_timings(Timings {
        resolved: Some(Vec::new()),
        ..Timings::default()
    });

    let refused = Server::start(&config, seams)
        .await
        .err()
        .expect("no address");

    assert!(matches!(refused, StartError::Listen(_)), "{refused:?}");
    assert_eq!(refused.exit_code(), 2);
}

/// Refuses one repository, or the whole store, and records every question.
#[derive(Default)]
struct RefusesOne {
    repository: Mutex<Option<(String, AuthError)>>,
    store: Mutex<Option<AuthError>>,
    asked: Mutex<Vec<(String, String)>>,
}

impl Authorizer for RefusesOne {
    fn allow(
        &self,
        _caller: &Caller,
        resource: Resource<'_>,
        _access: Access,
        method: &str,
    ) -> Result<(), AuthError> {
        self.asked
            .lock()
            .unwrap()
            .push((method.to_owned(), format!("{resource:?}")));
        match resource {
            Resource::Repository(id) => match &*self.repository.lock().unwrap() {
                Some((refused, answer)) if refused == id => Err(answer.clone()),
                _ => Ok(()),
            },
            Resource::Store => self.store.lock().unwrap().clone().map_or(Ok(()), Err),
            Resource::Unread => Ok(()),
        }
    }
}

const CREATE: &str = "/reef.store.v1.RepositoryService/CreateRepository";
const GET: &str = "/reef.store.v1.RepositoryService/GetRepository";
const INFO: &str = "/reef.store.v1.RepositoryService/GetStoreInfo";
const CHECK: &str = "/reef.store.v1.ObjectService/CheckObjects";
const PUT: &str = "/reef.store.v1.ObjectService/PutObjects";
const CONFIRM: &str = "/reef.store.v1.ObjectService/ConfirmObjects";
const FETCH_OBJECTS: &str = "/reef.store.v1.ObjectService/FetchObjects";
const FETCH_COMMITS: &str = "/reef.store.v1.ObjectService/FetchCommits";

fn same<T: std::fmt::Debug>(got: Result<T, tonic::Status>, wanted: &tonic::Status) {
    let got = got.expect_err(wanted.message());
    assert_eq!(
        (got.code(), got.message(), got.details()),
        (wanted.code(), wanted.message(), wanted.details())
    );
}

/// Every call the server answers asks about what it names. A call that is
/// registered and not listed here fails this test.
#[tokio::test(flavor = "multi_thread")]
#[allow(
    clippy::too_many_lines,
    reason = "every served call, one after another, under each refusal"
)]
async fn every_served_call_asks_about_the_repository_it_names() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let authorizer = Arc::new(RefusesOne::default());
    let mut seams = Seams::default();
    seams.authorizer = authorizer.clone();
    let server = serve(&store.config, seams).await;
    let admin = client::token(&store.config, Scope::Admin).await;
    server_reads_the_token(&server, &admin).await;
    let channel = client::connect(server.api_addr(), &server.pin())
        .await
        .unwrap();

    let mut answered = Vec::new();
    for path in reef_api::store_methods() {
        let answer = client::call(&channel, &admin, path).await;
        if answer.err().map(|status| status.code()) != Some(tonic::Code::Unimplemented) {
            answered.push(path);
        }
    }
    assert_eq!(
        answered,
        [
            CHECK,
            CONFIRM,
            FETCH_COMMITS,
            FETCH_OBJECTS,
            PUT,
            CREATE,
            GET,
            INFO
        ]
    );

    client::create(&channel, &admin, "kept").await.unwrap();
    let refused = client::create(&channel, &admin, "refused").await.unwrap();
    let id = refused.repository.unwrap().id;
    let hidden_role = AuthError::NoRole {
        repository: Some(id.clone()),
        needed: Role::Read,
    };
    let asked = |method: &str, resources: &[Resource<'_>]| {
        let wanted: Vec<_> = resources
            .iter()
            .map(|resource| (method.to_owned(), format!("{resource:?}")))
            .collect();
        assert_eq!(
            std::mem::take(&mut *authorizer.asked.lock().unwrap()),
            wanted
        );
    };

    for answer in [AuthError::Hidden, hidden_role] {
        *authorizer.repository.lock().unwrap() = Some((id.clone(), answer.clone()));
        authorizer.asked.lock().unwrap().clear();
        for reference in ["refused", id.as_str()] {
            // A hidden repository answers as one that does not exist.
            let wanted = match &answer {
                AuthError::Hidden => repository_not_found(reference),
                other => other.status(),
            };
            same(client::get(&channel, &admin, reference).await, &wanted);
            asked(GET, &[Resource::Unread, Resource::Repository(&id)]);
            same(
                client::check(&channel, &admin, reference, &[]).await,
                &wanted,
            );
            asked(CHECK, &[Resource::Unread, Resource::Repository(&id)]);
            let put = client::put(&channel, &admin, reference, Vec::new(), Vec::new());
            same(put.await, &wanted);
            asked(PUT, &[Resource::Unread, Resource::Repository(&id)]);
            same(client::confirm(&channel, &admin, reference).await, &wanted);
            asked(CONFIRM, &[Resource::Unread, Resource::Repository(&id)]);
            same(client::fetch(&channel, &admin, reference).await, &wanted);
            asked(
                FETCH_OBJECTS,
                &[Resource::Unread, Resource::Repository(&id)],
            );
            same(
                client::fetch_commits(&channel, &admin, reference).await,
                &wanted,
            );
            asked(
                FETCH_COMMITS,
                &[Resource::Unread, Resource::Repository(&id)],
            );
        }
        same(
            client::get(&channel, &admin, "absent").await,
            &repository_not_found("absent"),
        );
        asked(GET, &[Resource::Unread]);
        client::get(&channel, &admin, "kept").await.unwrap();
        authorizer.asked.lock().unwrap().clear();

        // Its name, to who may create repositories.
        let wanted = match &answer {
            AuthError::Hidden => name_taken("refused"),
            other => other.status(),
        };
        same(client::create(&channel, &admin, "refused").await, &wanted);
        asked(
            CREATE,
            &[Resource::Unread, Resource::Store, Resource::Repository(&id)],
        );
        client::store_info(&channel, &admin).await.unwrap();
        asked(INFO, &[Resource::Unread, Resource::Store]);
    }

    // Who may not create learns nothing of the name.
    let denied = AuthError::NoRole {
        repository: None,
        needed: Role::Maintain,
    };
    *authorizer.store.lock().unwrap() = Some(denied.clone());
    authorizer.asked.lock().unwrap().clear();
    for name in ["refused", "kept", "free"] {
        same(
            client::create(&channel, &admin, name).await,
            &denied.status(),
        );
        asked(CREATE, &[Resource::Unread, Resource::Store]);
    }
    server.shutdown().await;
}

/// Waits until `server` knows `token`, which it hears of by a notice.
async fn server_reads_the_token(server: &ServerHandle, token: &str) {
    let channel = client::connect(server.api_addr(), &server.pin())
        .await
        .unwrap();
    until("the replica reads the token", async || {
        client::store_info(&channel, token)
            .await
            .err()
            .is_none_or(|status| status.code() != tonic::Code::PermissionDenied)
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_never_handshakes_is_dropped() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let token = client::token(&store.config, Scope::Read).await;
    let seams = Seams::default().with_timings(Timings {
        handshake: Duration::from_millis(500),
        ..Timings::default()
    });
    let server = serve(&store.config, seams).await;
    let mut silent = TcpStream::connect(server.api_addr()).await.unwrap();

    // Another is answered meanwhile.
    let channel = client::connect(server.api_addr(), &server.pin())
        .await
        .unwrap();
    client::store_info(&channel, &token).await.unwrap();

    let mut byte = [0_u8; 1];
    let read = timeout(Duration::from_secs(10), silent.read(&mut byte))
        .await
        .expect("the server ends the connection");
    assert_eq!(read.unwrap_or(0), 0);
    server.shutdown().await;
}

/// A database that stops answering holds no call for long, and none past its
/// deadline.
#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_database_holds_no_call() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let token = client::token(&store.config, Scope::Read).await;
    let proxy = store.proxy(None).await;
    let config = store.through(&proxy);
    let patient = serve(&config, Seams::default()).await;
    let hurried = serve(
        &config,
        Seams::default().with_timings(Timings {
            deadline: Duration::from_millis(500),
            ..Timings::default()
        }),
    )
    .await;
    let to = async |server: &ServerHandle| {
        client::connect(server.api_addr(), &server.pin())
            .await
            .unwrap()
    };
    let (patient_channel, hurried_channel) = (to(&patient).await, to(&hurried).await);
    client::store_info(&patient_channel, &token).await.unwrap();

    proxy.silence();

    let started = Instant::now();
    let (bounded, cut_off) = tokio::join!(
        client::get(&patient_channel, &token, "absent"),
        client::get(&hurried_channel, &token, "absent"),
    );
    assert_eq!(bounded.unwrap_err().code(), tonic::Code::Unavailable);
    assert_eq!(cut_off.unwrap_err().code(), tonic::Code::DeadlineExceeded);
    assert!(started.elapsed() < Duration::from_secs(20));
}

/// Whether a call with `token` is refused as revoked.
async fn refused_as_revoked(channel: &Channel, token: &str) -> bool {
    client::store_info(channel, token)
        .await
        .is_err_and(|status| status.code() == tonic::Code::PermissionDenied)
}

async fn revoke(config: &Config, token: &str) {
    let id = token.split('_').nth(1).expect("reef_<id>_<secret>");
    reef_store::revoke_token(config, None, &SystemClock, id)
        .await
        .unwrap();
}

/// The tokens are read over a connection that requests cannot take.
#[tokio::test(flavor = "multi_thread")]
async fn a_revoked_token_stops_working_while_requests_hold_the_whole_pool() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::start(&services).await;
    store.config.database.max_connections = 2;
    let token = client::token(&store.config, Scope::Read).await;
    let server = serve(&store.config, Seams::default()).await;
    let channel = client::connect(server.api_addr(), &server.pin())
        .await
        .unwrap();
    client::store_info(&channel, &token).await.unwrap();
    let _taken = server.store().hooks().take_the_pool().await;

    revoke(&store.config, &token).await;

    until("the token is refused", async || {
        refused_as_revoked(&channel, &token).await
    })
    .await;
}

/// A notice that never comes delays a revocation by the poll and no more.
#[tokio::test(flavor = "multi_thread")]
async fn a_revoked_token_stops_working_on_the_timer_alone() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let token = client::token(&store.config, Scope::Read).await;
    let proxy = store.proxy(None).await;
    // The connection that listens hears nothing from its first statement on.
    proxy.deafen_every_from(b"LISTEN");
    let clock = Arc::new(ManualClock::default());
    let mut seams = Seams::default().with_timings(Timings {
        // Long, so that only the clock the test moves reaches it, and the
        // replica goes on judging the token meanwhile.
        token_poll: Duration::from_secs(20),
        token_age_limit: Duration::from_hours(1),
        ..Timings::default()
    });
    seams.clock = clock.clone();
    let server = serve(&store.through(&proxy), seams).await;
    let channel = client::connect(server.api_addr(), &server.pin())
        .await
        .unwrap();
    client::store_info(&channel, &token).await.unwrap();

    revoke(&store.config, &token).await;

    sleep(Duration::from_secs(2)).await;
    client::store_info(&channel, &token)
        .await
        .expect("nothing has told the replica yet");
    clock.advance(Duration::from_secs(30));
    // By the store's clock, not by waiting out 30 real seconds.
    timeout(
        Duration::from_secs(10),
        until("the token is refused", async || {
            refused_as_revoked(&channel, &token).await
        }),
    )
    .await
    .expect("the replica reads the tokens when its clock says to");
}

/// A connection that stops answering is found by the ping, made again, and
/// what was sent meanwhile is read over it.
#[tokio::test(flavor = "multi_thread")]
async fn a_notice_connection_that_goes_silent_is_made_again_and_read_after() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let token = client::token(&store.config, Scope::Read).await;
    let proxy = store.proxy(None).await;
    let seams = Seams::default().with_timings(Timings {
        token_poll: Duration::from_hours(1),
        token_age_limit: Duration::from_hours(2),
        key_poll: Duration::from_millis(200),
        ..Timings::default()
    });
    let server = serve(&store.through(&proxy), seams).await;
    let channel = client::connect(server.api_addr(), &server.pin())
        .await
        .unwrap();
    client::store_info(&channel, &token).await.unwrap();
    // Long enough to be listening.
    sleep(Duration::from_secs(1)).await;
    proxy.cut();

    revoke(&store.config, &token).await;

    until("the token is refused", async || {
        refused_as_revoked(&channel, &token).await
    })
    .await;
}

/// A reference no repository can have is refused without repeating it.
#[tokio::test(flavor = "multi_thread")]
async fn an_oversized_reference_is_answered_in_a_few_bytes() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let token = client::token(&store.config, Scope::Admin).await;
    let server = serve(&store.config, Seams::default()).await;
    let channel = client::connect(server.api_addr(), &server.pin())
        .await
        .unwrap();
    let huge = "\u{1}".repeat(4_000_000);

    let got = client::get(&channel, &token, &huge).await.unwrap_err();

    assert_eq!(got.code(), tonic::Code::NotFound, "{}", got.message());
    for answer in [
        got,
        client::create(&channel, &token, &huge).await.unwrap_err(),
    ] {
        let size = answer.message().len() + answer.details().len();
        assert!(size < 4096, "{} answered {size} bytes", answer.code());
    }
}

/// Every address the name has is listened on, and one of them taken refuses
/// the start.
#[tokio::test(flavor = "multi_thread")]
async fn every_address_of_the_listen_name_is_served() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::start(&services).await;
    let token = client::token(&store.config, Scope::Read).await;
    let holder = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = holder.local_addr().unwrap().port();
    let addresses: [SocketAddr; 2] = [
        format!("[::1]:{port}").parse().unwrap(),
        format!("127.0.0.1:{port}").parse().unwrap(),
    ];
    store.config.listen.address = format!("localhost:{port}");
    let seams = || {
        Seams::default().with_timings(Timings {
            resolved: Some(addresses.to_vec()),
            ..Timings::default()
        })
    };

    let refused = Server::start(&store.config, seams())
        .await
        .err()
        .expect("one of the addresses is taken");
    assert!(matches!(refused, StartError::Bind { .. }), "{refused:?}");
    assert_eq!(refused.exit_code(), 1);

    drop(holder);
    let server = serve(&store.config, seams()).await;
    for address in addresses {
        let channel = client::connect(address, &server.pin()).await.unwrap();
        client::store_info(&channel, &token).await.unwrap();
    }
}

/// Postgres may have no slot left for the connection a replica reads the tokens
/// over, as after a restart under load. It reads over a pooled one.
#[tokio::test(flavor = "multi_thread")]
async fn a_revocation_is_heard_with_no_free_connection_in_postgres() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let token = client::token(&store.config, Scope::Read).await;
    let mut servers = Vec::new();
    for _ in 0..3 {
        let server = serve(&store.config, Seams::default()).await;
        let channel = client::connect(server.api_addr(), &server.pin())
            .await
            .unwrap();
        client::store_info(&channel, &token).await.unwrap();
        servers.push((server, channel));
    }
    let sql = store.sql().await;
    // No connection for the store from now on. The pools keep theirs.
    sql.batch_execute(&format!("ALTER ROLE {} CONNECTION LIMIT 0", store.name()))
        .await
        .unwrap();
    // By hand, as the command would need a connection too.
    sql.execute(
        "UPDATE tokens SET revoked_at = now() WHERE token_id = $1",
        &[&token.split('_').nth(1).unwrap()],
    )
    .await
    .unwrap();
    sql.batch_execute("SELECT pg_notify('reef_store', 'tokens')")
        .await
        .unwrap();

    for (_, channel) in &servers {
        until("the token is refused", async || {
            refused_as_revoked(channel, &token).await
        })
        .await;
    }
}

/// The `cause` a call is refused with, where it is `UNAVAILABLE`.
async fn unavailable_for(channel: &Channel, token: &str) -> Option<String> {
    let status = client::store_info(channel, token).await.err()?;
    (status.code() == tonic::Code::Unavailable).then(|| {
        let detail = reef_api::error::detail(&status).expect("a detail");
        assert!(detail.metadata.contains_key("retry_after_ms"), "{detail:?}");
        detail.metadata.get("cause").cloned().unwrap_or_default()
    })
}

/// A database that answers everything but the read of the tokens. What a
/// replica knows of them is good for so long, and then nothing is accepted on
/// it.
#[tokio::test(flavor = "multi_thread")]
async fn calls_are_refused_while_the_tokens_cannot_be_read() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let kept = client::token(&store.config, Scope::Read).await;
    let revoked = client::token(&store.config, Scope::Read).await;
    let clock = Arc::new(ManualClock::default());
    let hour = Duration::from_hours(1);
    let mut seams = Seams::default().with_timings(Timings {
        token_age_limit: hour,
        ..Timings::default()
    });
    seams.clock = clock.clone();
    let server = serve(&store.config, seams).await;
    let channel = client::connect(server.api_addr(), &server.pin())
        .await
        .unwrap();
    client::store_info(&channel, &kept).await.unwrap();
    let sql = store.sql().await;
    let role = store.name();
    sql.batch_execute(&format!("REVOKE SELECT ON tokens FROM {role}"))
        .await
        .unwrap();

    // Read lately enough, though no read has worked since.
    clock.advance(hour / 2);
    sleep(Duration::from_secs(2)).await;
    client::store_info(&channel, &kept).await.unwrap();

    clock.advance(hour / 2 + Duration::from_secs(1));
    assert_eq!(
        unavailable_for(&channel, &kept).await.as_deref(),
        Some("tokens_unread")
    );
    // Before the token is looked at: no token is judged at all.
    assert_eq!(
        unavailable_for(&channel, "reef_0000000000000000_wrong")
            .await
            .as_deref(),
        Some("tokens_unread")
    );

    sql.execute(
        "UPDATE tokens SET revoked_at = now() WHERE token_id = $1",
        &[&revoked.split('_').nth(1).unwrap()],
    )
    .await
    .unwrap();
    sql.batch_execute(&format!("GRANT SELECT ON tokens TO {role}"))
        .await
        .unwrap();

    until("a read works again", async || {
        client::store_info(&channel, &kept).await.is_ok()
    })
    .await;
    assert!(refused_as_revoked(&channel, &revoked).await);
}

/// The age of the tokens is judged as a call arrives: one already accepted
/// goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_accepted_before_the_tokens_grew_old_finishes() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let admin = client::token(&store.config, Scope::Admin).await;
    let clock = Arc::new(ManualClock::default());
    let mut seams = Seams::default().with_timings(Timings {
        token_poll: Duration::from_secs(1),
        token_age_limit: Duration::from_secs(10),
        ..Timings::default()
    });
    seams.clock = clock.clone();
    let server = serve(&store.config, seams).await;
    let channel = client::connect(server.api_addr(), &server.pin())
        .await
        .unwrap();
    until("the server owns its bucket", async || {
        client::create(&channel, &admin, "first").await.is_ok()
    })
    .await;
    let held = store.hold_creations().await;
    let call = tokio::spawn({
        let (channel, admin) = (channel.clone(), admin.clone());
        async move { client::create(&channel, &admin, "held").await }
    });
    store.until_blocked(1).await;

    store
        .sql()
        .await
        .batch_execute(&format!("REVOKE SELECT ON tokens FROM {}", store.name()))
        .await
        .unwrap();
    clock.advance(Duration::from_secs(11));
    until("new calls are refused", async || {
        unavailable_for(&channel, &admin).await.as_deref() == Some("tokens_unread")
    })
    .await;
    held.commit().await;

    let created = call.await.unwrap().expect("the call in flight finishes");
    assert_eq!(created.repository.unwrap().name, "held");
}

/// A server that stayed up when the database failed over answers with rows that
/// lack the record's last commit, and with the tokens as they were. A read from
/// such a row is not one the replica goes by.
#[tokio::test(flavor = "multi_thread")]
async fn tokens_are_not_read_beside_a_row_that_lacks_the_record() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let token = client::token(&store.config, Scope::Read).await;
    let seams = Seams::default().with_timings(Timings {
        token_poll: Duration::from_millis(500),
        token_age_limit: Duration::from_secs(5),
        ..Timings::default()
    });
    let server = serve(&store.config, seams).await;
    let channel = client::connect(server.api_addr(), &server.pin())
        .await
        .unwrap();
    client::store_info(&channel, &token).await.unwrap();
    let sql = store.sql().await;

    // The row as such a server has it: a generation before the record's.
    let generation: i64 = sql
        .query_one(
            "WITH was AS (SELECT owner_generation FROM store_meta FOR UPDATE)
             UPDATE store_meta SET owner_generation = 0 FROM was
             RETURNING was.owner_generation",
            &[],
        )
        .await
        .unwrap()
        .get(0);

    until("calls are refused", async || {
        unavailable_for(&channel, &token).await.as_deref() == Some("tokens_unread")
    })
    .await;
    sql.execute(
        "UPDATE store_meta SET owner_generation = $1",
        &[&generation],
    )
    .await
    .unwrap();
    until("a read works again", async || {
        client::store_info(&channel, &token).await.is_ok()
    })
    .await;
}

/// A connection made before a read may be to a server that a failover has left.
/// None is kept from one read to the next, and without a lease, which is what
/// would judge a pooled one, only a new one is read over.
#[tokio::test(flavor = "multi_thread")]
async fn without_a_lease_the_tokens_are_read_over_a_new_connection_only() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let token = client::token(&store.config, Scope::Read).await;
    let clock = Arc::new(ManualClock::default());
    // No loop renews the lease: it ends when the test's clock passes it.
    let mut seams = Seams::default().with_timings(Timings {
        replica: BY_HAND,
        ..Timings::default()
    });
    seams.clock = clock.clone();
    let server = serve(&store.config, seams).await;
    let channel = client::connect(server.api_addr(), &server.pin())
        .await
        .unwrap();
    client::store_info(&channel, &token).await.unwrap();
    let sql = store.sql().await;
    until("no connection is kept for the tokens", async || {
        sql.query_one(
            "SELECT count(*) FROM pg_stat_activity
             WHERE datname = current_database() AND application_name = 'reef-store-tokens'",
            &[],
        )
        .await
        .unwrap()
        .get::<_, i64>(0)
            == 0
    })
    .await;

    sql.batch_execute(&format!("ALTER ROLE {} CONNECTION LIMIT 0", store.name()))
        .await
        .unwrap();
    clock.advance(Duration::from_secs(31));
    sleep(Duration::from_secs(3)).await;
    assert_eq!(
        unavailable_for(&channel, &token).await.as_deref(),
        Some("tokens_unread"),
        "read over a pooled connection"
    );

    sql.batch_execute(&format!("ALTER ROLE {} CONNECTION LIMIT -1", store.name()))
        .await
        .unwrap();
    until("a read over a new connection works", async || {
        client::store_info(&channel, &token).await.is_ok()
    })
    .await;
}

/// A pooled connection may be on a server that a failover left. On a busy
/// replica the drop of the idle ones misses it, and it comes back to the pool.
/// It is read over only while the record has changed in the last 30 s.
#[tokio::test(flavor = "multi_thread")]
async fn a_busy_pool_is_not_read_over_once_the_record_stands_still() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::start(&services).await;
    store.config.database.max_connections = 2;
    let token = client::token(&store.config, Scope::Read).await;
    let clock = Arc::new(ManualClock::default());
    // No loop beats, so the record changes only if the test has it.
    let mut seams = Seams::default().with_timings(Timings {
        replica: BY_HAND,
        ..Timings::default()
    });
    seams.clock = clock.clone();
    let server = serve(&store.config, seams).await;
    let channel = client::connect(server.api_addr(), &server.pin())
        .await
        .unwrap();
    client::store_info(&channel, &token).await.unwrap();
    let busy = server.store().hooks().take_the_pool().await;
    store
        .sql()
        .await
        .batch_execute(&format!("ALTER ROLE {} CONNECTION LIMIT 0", store.name()))
        .await
        .unwrap();

    clock.advance(Duration::from_secs(31));
    // Renews the lease and finds the record as it was. No connection is idle
    // for it to drop, and none is free for its look at the row.
    assert!(!server.store().hooks().poll().await);
    busy.give_back();
    sleep(Duration::from_secs(3)).await;

    assert_eq!(
        unavailable_for(&channel, &token).await.as_deref(),
        Some("tokens_unread"),
        "read over a pooled connection"
    );
}

/// A connection with TLS done and nothing sent over it.
type Quiet = Box<dyn AsyncRead + Unpin + Send>;

/// Connects to `address`, a server or a balancer before it, and says nothing.
async fn quiet(address: SocketAddr, pin: &str) -> std::io::Result<Quiet> {
    let url = RemoteUrl::parse(&format!("https://{address}")).expect("a URL");
    match tls_connect(&url, Some(pin)).await {
        Ok(stream) => Ok(Box::new(stream)),
        Err(Ok(failure)) => Err(std::io::Error::other(failure)),
        Err(Err(error)) => Err(error),
    }
}

/// Whether the other end ends `connection` within `within`.
async fn ends(connection: &mut (impl AsyncRead + Unpin), within: Duration) -> bool {
    let mut read = Vec::new();
    timeout(within, connection.read_to_end(&mut read))
        .await
        .is_ok()
}

const AT_ONCE: Duration = Duration::from_secs(5);
/// Long enough to say a connection was left open.
const A_WHILE: Duration = Duration::from_millis(500);

/// A server that trusts this machine to say who its clients are.
fn behind_a_proxy(store: &mut TestStore) {
    store.config.listen.trusted_proxies = vec!["127.0.0.1".parse().unwrap()];
}

/// Whether a call reaches the store from `address`.
async fn answers(address: SocketAddr, pin: &str, token: &str) -> bool {
    match client::connect(address, pin).await {
        Ok(channel) => client::store_info(&channel, token).await.is_ok(),
        Err(_) => false,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_trusted_proxy_must_send_proxy_v2() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::start(&services).await;
    // As a dual-stack listener would show it.
    store.config.listen.trusted_proxies = vec!["::ffff:127.0.0.1".parse().unwrap()];
    let token = client::token(&store.config, Scope::Read).await;
    let server = serve(
        &store.config,
        Seams::default().with_timings(Timings {
            proxy_header: Duration::from_secs(1),
            ..Timings::default()
        }),
    )
    .await;
    server_reads_the_token_through(&server, &token).await;
    let (address, pin) = (server.api_addr(), server.pin());

    // No header, so TLS comes first; version 1; and a header that stops half way.
    client::connect(address, &pin).await.expect_err("no header");
    let v1 = b"PROXY TCP4 203.0.113.7 127.0.0.1 49152 7470\r\n".to_vec();
    for wrong in [Vec::new(), v1] {
        let through = Balancer::sending(address, wrong).await;
        client::connect(through.address, &pin)
            .await
            .expect_err("not version 2");
    }
    let mut half = TcpStream::connect(address).await.unwrap();
    half.write_all(&balancer::header("203.0.113.7".parse().unwrap())[..14])
        .await
        .unwrap();
    assert!(!ends(&mut half, A_WHILE).await, "closed before its time");
    assert!(ends(&mut half, AT_ONCE).await, "a half header holds on");

    // A client's header, and the balancer's own health check.
    for first in [
        balancer::header("203.0.113.7".parse().unwrap()),
        balancer::local(),
    ] {
        let through = Balancer::sending(address, first).await;
        assert!(answers(through.address, &pin, &token).await);
    }
    server.shutdown().await;
}

/// A peer that is not a trusted proxy is who it connects as, whatever it says.
#[tokio::test(flavor = "multi_thread")]
async fn a_header_from_an_untrusted_peer_is_not_believed() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::start(&services).await;
    store.config.listen.trusted_proxies = vec!["192.0.2.1".parse().unwrap()];
    let token = client::token(&store.config, Scope::Read).await;
    let server = serve(&store.config, Seams::default()).await;
    server_reads_the_token_through(&server, &token).await;

    let through = Balancer::of(server.api_addr(), "203.0.113.7").await;

    client::connect(through.address, &server.pin())
        .await
        .expect_err("the header is no TLS");
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_client_address_comes_from_the_proxy_header() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::start(&services).await;
    behind_a_proxy(&mut store);
    store.config.listen.max_connections_per_address = 1;
    let server = serve(&store.config, Seams::default()).await;
    let pin = server.pin();
    let of = async |client| Balancer::of(server.api_addr(), client).await;
    let mut held = Vec::new();

    for (first, same, other) in [
        ("203.0.113.7", "::ffff:203.0.113.7", "203.0.113.8"),
        // One /64, and the next.
        (
            "2001:db8::1",
            "2001:db8::ffff:ffff:ffff:2",
            "2001:db8:0:1::1",
        ),
    ] {
        let (first, same, other) = (of(first).await, of(same).await, of(other).await);
        held.push(quiet(first.address, &pin).await.unwrap());
        quiet(same.address, &pin)
            .await
            .map(drop)
            .expect_err("that address holds its connection");
        held.push(quiet(other.address, &pin).await.unwrap());
    }
    server.shutdown().await;
}

/// One address that opens connections and sends nothing takes its own share
/// of the handshakes, and the rest are another's.
#[tokio::test(flavor = "multi_thread")]
async fn an_address_that_never_handshakes_leaves_the_others_theirs() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::start(&services).await;
    behind_a_proxy(&mut store);
    let token = client::token(&store.config, Scope::Read).await;
    let server = serve(&store.config, Seams::default()).await;
    let flooding = Balancer::of(server.api_addr(), "203.0.113.7").await;
    let mut silent = Vec::new();
    for _ in 0..300 {
        silent.push(TcpStream::connect(flooding.address).await.unwrap());
    }
    // Over its share, a connection is closed at once, not left to wait.
    let mut over = TcpStream::connect(flooding.address).await.unwrap();
    assert!(ends(&mut over, AT_ONCE).await, "it was left waiting");

    let another = Balancer::of(server.api_addr(), "203.0.113.8").await;

    timeout(
        AT_ONCE,
        server_reads_the_token_at(another.address, &server.pin(), &token),
    )
    .await
    .expect("another address does not wait for the flood");
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_address_holds_no_more_than_its_connections() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let server = serve(&store.config, Seams::default()).await;
    let (address, pin) = (server.api_addr(), server.pin());
    let mut held = Vec::new();
    for _ in 0..256 {
        held.push(quiet(address, &pin).await.unwrap());
    }

    let mut over = TcpStream::connect(address).await.unwrap();

    assert!(
        ends(&mut over, AT_ONCE).await,
        "the 257th connection from one address was not closed"
    );
    held.pop();
    until("its place is free again", async || {
        quiet(address, &pin).await.is_ok()
    })
    .await;
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unauthenticated_connection_is_closed_after_30_s() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let token = client::token(&store.config, Scope::Read).await;
    let clock = Arc::new(ManualClock::default());
    let control = ServerControl {
        clock: clock.clone(),
        framing: None,
        store: None,
    };
    let mut seams = Seams::default().with_timings(Timings {
        // Past the clock's jump: this is not about the tokens' age.
        token_age_limit: Duration::from_hours(1),
        ..Timings::default()
    });
    seams.clock = clock;
    let server = serve(&store.config, seams).await;
    let mut silent = quiet(server.api_addr(), &server.pin()).await.unwrap();
    let shown = Balancer::sending(server.api_addr(), Vec::new()).await;
    let channel = client::connect(shown.address, &server.pin()).await.unwrap();
    client::store_info(&channel, &token).await.unwrap();

    assert!(!ends(&mut silent, A_WHILE).await, "closed at once");
    assert!(control.advance_clock(Duration::from_secs(31)));

    assert!(
        ends(&mut silent, AT_ONCE).await,
        "a connection that showed no token is still open after 30 s"
    );
    client::store_info(&channel, &token)
        .await
        .expect("one that showed a token stays");
    server.shutdown().await;
}

/// Enough answers to have stopped.
const SETTLED: Duration = Duration::from_secs(2);

/// What a connection costs before it has shown a live token is what was read
/// of it: its first 8 requests and 32 KiB, and no more until it shows one.
/// One that fills that and shows none is closed, long before its 30 s.
#[tokio::test(flavor = "multi_thread")]
async fn a_connection_that_showed_no_token_is_read_no_further_than_its_share() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let clock = Arc::new(ManualClock::default());
    let control = ServerControl {
        clock: clock.clone(),
        framing: None,
        store: None,
    };
    let mut seams = Seams::default();
    seams.clock = clock;
    let server = serve(&store.config, seams).await;
    // A path no service declares, which is refused without counting toward
    // the address's backoff.
    let small = http2::Request {
        path: "/a/b",
        token: None,
        padding: 0,
    };
    let large = http2::Request {
        padding: 8 * 1024,
        ..small
    };

    let mut within = http2::Connection::open(server.api_addr(), &server.pin()).await;
    within.send(&small, 8).await;
    assert_eq!(within.answered(SETTLED).await, 8);
    let mut many = http2::Connection::open(server.api_addr(), &server.pin()).await;
    many.send(&small, 200).await;
    assert_eq!(many.answered(SETTLED).await, 8, "requests");
    let mut big = http2::Connection::open(server.api_addr(), &server.pin()).await;
    big.send(&large, 10).await;
    assert_eq!(big.answered(SETTLED).await, 3, "of 8 KiB each");

    assert!(control.advance_clock(Duration::from_secs(2)));
    assert!(many.ends(AT_ONCE).await, "left open, read no further");
    assert!(big.ends(AT_ONCE).await, "left open, read no further");
    assert!(!within.ends(A_WHILE).await, "closed before its 30 s");
    server.shutdown().await;
}

/// A client may send all it has before its token is judged, more than a
/// connection that shows none is read of. Once one is judged live the rest is
/// read, and every request is answered.
#[tokio::test(flavor = "multi_thread")]
async fn a_burst_behind_a_live_token_is_all_answered() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let token = client::token(&store.config, Scope::Read).await;
    let server = serve(&store.config, Seams::default()).await;
    server_reads_the_token(&server, &token).await;
    let call = http2::Request {
        path: INFO,
        token: Some(&token),
        padding: 512,
    };

    let mut burst = http2::Connection::open(server.api_addr(), &server.pin()).await;
    burst.send(&call, 500).await;

    assert_eq!(burst.answered(SETTLED).await, 500);
    server.shutdown().await;
}

/// A revoked token keeps nothing: not a call, on a connection it opened while
/// it was live, and not the connection for long, however full the table is.
#[tokio::test(flavor = "multi_thread")]
async fn a_full_table_does_not_keep_a_revoked_token() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::start(&services).await;
    store.config.listen.max_connections = 1;
    let token = client::token(&store.config, Scope::Read).await;
    let next = client::token(&store.config, Scope::Read).await;
    let clock = Arc::new(ManualClock::default());
    let mut seams = Seams::default().with_timings(Timings {
        token_age_limit: Duration::from_hours(1),
        ..Timings::default()
    });
    seams.clock = clock.clone();
    let server = serve(&store.config, seams).await;
    let (address, pin) = (server.api_addr(), server.pin());
    let held = Balancer::sending(address, Vec::new()).await;
    let channel = client::connect(held.address, &pin).await.unwrap();
    client::store_info(&channel, &token).await.unwrap();
    client::connect(address, &pin)
        .await
        .expect_err("the table is full");

    revoke(&store.config, &token).await;

    until("the token is refused on its own connection", async || {
        refused_as_revoked(&channel, &token).await
    })
    .await;
    // It no longer counts as shown, and the connection has 30 s to show another.
    sleep(Duration::from_secs(2)).await;
    clock.advance(Duration::from_secs(31));
    until("the place is free", async || {
        answers(address, &pin, &next).await
    })
    .await;
    server.shutdown().await;
}

/// Sends `count` calls with a token nobody has on `channel`, which is read no
/// further than 8 of them.
async fn guess(channel: &Channel, count: usize) {
    for _ in 0..count {
        let refused = client::store_info(channel, "reef_0000000000000000_guess")
            .await
            .expect_err("no such token");
        assert_eq!(refused.code(), tonic::Code::PermissionDenied);
    }
}

/// `count` refused calls from `address`, over as many connections as they take.
async fn guesses(address: SocketAddr, pin: &str, count: usize) {
    for first in (0..count).step_by(8) {
        let channel = client::connect(address, pin).await.unwrap();
        guess(&channel, 8.min(count - first)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shared_address_with_a_live_token_is_never_backed_off() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::start(&services).await;
    behind_a_proxy(&mut store);
    let token = client::token(&store.config, Scope::Read).await;
    let clock = Arc::new(ManualClock::default());
    let mut seams = Seams::default().with_timings(Timings {
        token_age_limit: Duration::from_hours(100),
        ..Timings::default()
    });
    seams.clock = clock.clone();
    let server = serve(&store.config, seams).await;
    let pin = server.pin();
    let shared = Balancer::of(server.api_addr(), "203.0.113.7").await;
    server_reads_the_token_at(shared.address, &pin, &token).await;
    let good = client::connect(shared.address, &pin).await.unwrap();
    client::store_info(&good, &token).await.unwrap();

    // Long past the ten minutes an idle token vouches for: the open connection
    // still does.
    for _ in 0..3 {
        guesses(shared.address, &pin, 20).await;
        clock.advance(Duration::from_mins(20));
        client::store_info(&good, &token)
            .await
            .expect("an old connection");
        assert!(
            answers(shared.address, &pin, &token).await,
            "a new connection"
        );
        guesses(shared.address, &pin, 20).await;
        assert!(
            answers(shared.address, &pin, &token).await,
            "a new connection"
        );
    }
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_address_with_no_live_token_backs_off() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::start(&services).await;
    behind_a_proxy(&mut store);
    let token = client::token(&store.config, Scope::Read).await;
    let clock = Arc::new(ManualClock::default());
    let mut seams = Seams::default().with_timings(Timings {
        token_age_limit: Duration::from_hours(100),
        ..Timings::default()
    });
    seams.clock = clock.clone();
    let server = serve(&store.config, seams).await;
    let pin = server.pin();
    let guessing = Balancer::of(server.api_addr(), "203.0.113.7").await;
    let another = Balancer::of(server.api_addr(), "203.0.113.8").await;
    server_reads_the_token_at(another.address, &pin, &token).await;

    guesses(guessing.address, &pin, 10).await;

    // The one new connection of this second.
    let mut trial = quiet(guessing.address, &pin).await.unwrap();
    client::connect(guessing.address, &pin)
        .await
        .expect_err("in backoff, closed before TLS");
    assert!(answers(another.address, &pin, &token).await);
    assert!(
        !ends(&mut trial, A_WHILE).await,
        "a silent one has its 30 s"
    );
    // The next second's, closed at its first refused token.
    clock.advance(Duration::from_secs(1));
    let watched = Balancer::of(server.api_addr(), "203.0.113.7").await;
    let trial = client::connect(watched.address, &pin).await.unwrap();
    assert_eq!(watched.ended(), 0);
    guess(&trial, 1).await;
    until("it is closed for that", async || watched.ended() == 1).await;
    // A minute after it began, any number connect.
    clock.advance(Duration::from_mins(1));
    let mut both = Vec::new();
    for _ in 0..2 {
        both.push(
            client::connect(guessing.address, &pin)
                .await
                .expect("the backoff is over"),
        );
    }
    server.shutdown().await;
}

/// One machine that keeps retrying with a token that no longer works does not
/// shut its neighbours out, also one that has shown no token yet.
#[tokio::test(flavor = "multi_thread")]
async fn a_bad_client_that_retries_cannot_keep_a_neighbour_out() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::start(&services).await;
    behind_a_proxy(&mut store);
    let token = client::token(&store.config, Scope::Read).await;
    let clock = Arc::new(ManualClock::default());
    let mut seams = Seams::default().with_timings(Timings {
        token_age_limit: Duration::from_hours(100),
        ..Timings::default()
    });
    seams.clock = clock.clone();
    let server = serve(&store.config, seams).await;
    let pin = server.pin();
    let shared = Balancer::of(server.api_addr(), "203.0.113.7").await;
    let elsewhere = Balancer::of(server.api_addr(), "203.0.113.8").await;
    server_reads_the_token_at(elsewhere.address, &pin, &token).await;
    // A new connection for each try, as a command run again makes.
    let bad = async || {
        let Ok(channel) = client::connect(shared.address, &pin).await else {
            return;
        };
        let _ = client::store_info(&channel, "reef_0000000000000000_guess").await;
    };
    // Twenty a minute, for two minutes: long in backoff.
    for _ in 0..40 {
        bad().await;
        clock.advance(Duration::from_secs(3));
    }

    for round in 0..5 {
        // The neighbour tries just after the bad client, which is the worst
        // time, and again a second on.
        bad().await;
        let mut got_in = answers(shared.address, &pin, &token).await;
        for _ in 0..2 {
            if got_in {
                break;
            }
            clock.advance(Duration::from_secs(1));
            got_in = answers(shared.address, &pin, &token).await;
        }
        assert!(got_in, "round {round}: the neighbour is shut out");
        // Eleven quiet minutes, after which it is a stranger again.
        clock.advance(Duration::from_mins(11));
        for _ in 0..10 {
            bad().await;
            clock.advance(Duration::from_secs(3));
        }
    }
    server.shutdown().await;
}

/// A revoked token vouches for its address no longer than any that stopped
/// being used, and backoff changes nothing about what is refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_revoked_token_is_refused_from_a_backed_off_address() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::start(&services).await;
    behind_a_proxy(&mut store);
    let token = client::token(&store.config, Scope::Read).await;
    let clock = Arc::new(ManualClock::default());
    let mut seams = Seams::default().with_timings(Timings {
        token_age_limit: Duration::from_hours(100),
        ..Timings::default()
    });
    seams.clock = clock.clone();
    let server = serve(&store.config, seams).await;
    let pin = server.pin();
    let shared = Balancer::of(server.api_addr(), "203.0.113.7").await;
    server_reads_the_token_at(shared.address, &pin, &token).await;
    revoke(&store.config, &token).await;
    let first = client::connect(shared.address, &pin).await.unwrap();
    until("the token is refused", async || {
        refused_as_revoked(&first, &token).await
    })
    .await;
    // Until its connections have stopped vouching, and ten minutes on.
    sleep(Duration::from_secs(2)).await;
    clock.advance(Duration::from_mins(11));
    let open = client::connect(shared.address, &pin).await.unwrap();

    guesses(shared.address, &pin, 10).await;

    // This second's one new connection, after which the next is closed.
    let _trial = quiet(shared.address, &pin).await.unwrap();
    client::connect(shared.address, &pin)
        .await
        .expect_err("in backoff: a revoked token vouches for nothing");
    assert!(refused_as_revoked(&open, &token).await);
    server.shutdown().await;
}

fn refused_at(result: Result<impl std::fmt::Debug, tonic::Status>, limit: &str) {
    let status = result.expect_err(limit);
    assert_eq!(status.code(), tonic::Code::ResourceExhausted, "{status:?}");
    let detail = reef_api::error::detail(&status).expect("a detail");
    assert_eq!(detail.reason, "");
    assert_eq!(detail.metadata["limit"], limit);
    assert!(detail.metadata.contains_key("retry_after_ms"), "{detail:?}");
}

/// Each bound on calls in flight refuses the one over it, and no one else.
#[tokio::test(flavor = "multi_thread")]
async fn a_token_and_a_repository_have_only_so_many_calls_in_flight() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    for (timings, limit) in [
        (
            Timings {
                calls_per_token: 1,
                ..Timings::default()
            },
            "calls_per_token",
        ),
        (
            Timings {
                writes_per_repository: 1,
                ..Timings::default()
            },
            "writes_per_repository",
        ),
    ] {
        let store = TestStore::start(&services).await;
        let one = client::token(&store.config, Scope::Admin).await;
        let other = client::token(&store.config, Scope::Admin).await;
        let server = serve(&store.config, Seams::default().with_timings(timings)).await;
        server_reads_the_token_through(&server, &one).await;
        server_reads_the_token_through(&server, &other).await;
        let channel = client::connect(server.api_addr(), &server.pin())
            .await
            .unwrap();
        let held = store.hold_creations().await;
        let name = format!("held-{}", limit.replace('_', "-"));
        let first = tokio::spawn({
            let (channel, one, name) = (channel.clone(), one.clone(), name.clone());
            async move { client::create(&channel, &one, &name).await.map(drop) }
        });
        store.until_blocked(1).await;

        if limit == "calls_per_token" {
            refused_at(client::store_info(&channel, &one).await, limit);
        } else {
            refused_at(client::create(&channel, &other, &name).await, limit);
        }
        client::store_info(&channel, &other)
            .await
            .expect("another token, and another repository");

        held.commit().await;
        first.await.unwrap().expect("the held call");
        client::store_info(&channel, &one)
            .await
            .expect("its place is free again");
        server.shutdown().await;
    }
}

/// Waits until a new server knows `token`, over a connection of its own.
async fn server_reads_the_token_at(address: SocketAddr, pin: &str, token: &str) {
    until("the replica reads the token", async || {
        answers(address, pin, token).await
    })
    .await;
}

/// [`server_reads_the_token_at`] for a server, through a balancer where it
/// trusts this machine to be one.
async fn server_reads_the_token_through(server: &ServerHandle, token: &str) {
    let through = Balancer::of(server.api_addr(), "198.51.100.1").await;
    let pin = server.pin();
    until("the replica reads the token", async || {
        answers(server.api_addr(), &pin, token).await || answers(through.address, &pin, token).await
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn it_serves_an_address_that_is_not_loopback() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::start(&services).await;
    "0.0.0.0:0".clone_into(&mut store.config.listen.address);
    let token = client::token(&store.config, Scope::Read).await;
    let server = serve(&store.config, Seams::default()).await;
    let address = SocketAddr::from(([127, 0, 0, 1], server.api_addr().port()));
    assert!(answers(address, &server.pin(), &token).await);
    server.shutdown().await;
}

/// Each refusal an operator acts on is in the log at the default level, with
/// the address as the limits count it: IPv6 by its /64.
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_is_logged_with_the_address_as_it_is_counted() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::start(&services).await;
    "[::1]:0".clone_into(&mut store.config.listen.address);
    store.config.listen.trusted_proxies = vec!["::1".parse().unwrap()];
    store.config.listen.max_connections_per_address = 1;
    let server = Served::start(&store).await;
    let refused = async |address: &str| {
        server
            .logs(address, |event| {
                event["level"] == "WARN" && event["address"] == address
            })
            .await
    };

    // No header from a listed address.
    let mut bare = TcpStream::connect(server.address()).await.unwrap();
    bare.write_all(b"not a proxy header").await.unwrap();
    let said = refused("::").await;
    assert_eq!(said["message"], "a trusted proxy's connection was refused");

    // Two from one /64, where an address holds one.
    let mut held = Vec::new();
    for client in ["2001:db8::1", "2001:db8::2"] {
        let mut stream = TcpStream::connect(server.address()).await.unwrap();
        stream
            .write_all(&balancer::header(client.parse().unwrap()))
            .await
            .unwrap();
        held.push(stream);
    }
    let said = refused("2001:db8::").await;
    assert_eq!(said["limit"], "connections_per_address");
}
