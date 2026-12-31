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
use reef_store::clock::SystemClock;
use reef_store::config::{Config, ListenConfig};
use reef_store::testing::{ManualClock, Timings};
use reef_store::{Seams, Server, ServerHandle, StartError};
use reef_store_core::errors::repository_not_found;
use reef_store_core::repository::name_taken;
use support::TestServices;
use support::client;
use support::store::{TestStore, until};
use tokio::io::AsyncReadExt as _;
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
async fn it_listens_on_this_machine_only() {
    let mut config = Config::default();
    "postgresql://reef@127.0.0.1:1/reef".clone_into(&mut config.database.url);
    "https://s3.example.com".clone_into(&mut config.bucket.endpoint);
    "reef".clone_into(&mut config.bucket.name);
    config.bucket.access_key_id_file = "/nonexistent/id".into();
    config.bucket.secret_access_key_file = "/nonexistent/key".into();
    let lan: SocketAddr = "192.168.1.10:7470".parse().unwrap();
    let here: SocketAddr = "127.0.0.1:7470".parse().unwrap();
    let mapped: SocketAddr = "[::ffff:10.0.0.5]:7470".parse().unwrap();
    let named = "store.example:7470";

    for (address, resolved) in [
        ("0.0.0.0:7470", None),
        ("[::]:7470", None),
        ("192.168.1.10:7470", None),
        (named, Some(vec![lan])),
        (named, Some(vec![here, lan])),
        (named, Some(vec![mapped])),
        (named, Some(Vec::new())),
    ] {
        address.clone_into(&mut config.listen.address);
        let seams = Seams::default().with_timings(Timings {
            resolved,
            ..Timings::default()
        });
        let refused = Server::start(&config, seams).await.err().expect(address);
        assert!(matches!(refused, StartError::Listen(_)), "{refused:?}");
        assert_eq!(refused.exit_code(), 2, "{address}");
    }
    // The default is one of the addresses refused.
    let refused = Server::start(
        &Config {
            listen: ListenConfig::default(),
            ..config.clone()
        },
        Seams::default(),
    )
    .await
    .err()
    .expect("the default listens everywhere");
    let said = refused.to_string();
    assert!(said.contains("not a loopback address"), "{said}");
    assert!(said.contains("127.0.0.1:7470"), "{said}");

    for address in ["127.0.0.1:0", "[::1]:0", "localhost:0"] {
        address.clone_into(&mut config.listen.address);
        let further = Server::start(&config, Seams::default())
            .await
            .err()
            .expect("there is no bucket");
        assert!(
            !matches!(further, StartError::Listen(_)),
            "{address}: {further}"
        );
    }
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
    assert_eq!(answered, [CREATE, GET, INFO]);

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
    reef_store::revoke_token(config, &SystemClock, id)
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
    let mut seams = Seams::default();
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
