//! The ops port: health, readiness and metrics (ADR 0129 decision 14).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    reason = "test helpers outside #[test] fns: a panic is the failure report, and a skip is said on stdout"
)]

mod support;

use std::net::SocketAddr;
use std::time::Duration;

use reef_api::store::auth::Scope;
use reef_store::testing::{Knobs, Timings};
use reef_store::{Seams, Server, ServerHandle};
use support::TestServices;
use support::client;
use support::store::{BY_HAND, TestStore, until};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::time::timeout;

async fn serve(store: &TestStore, seams: Seams) -> ServerHandle {
    Server::start(&store.config, seams).await.unwrap()
}

/// A `GET` of `path` on the ops port: the status and the body.
async fn get(ops: SocketAddr, path: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(ops).await.unwrap();
    let request = format!("GET {path} HTTP/1.1\r\nHost: a\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = String::new();
    timeout(Duration::from_secs(5), stream.read_to_string(&mut answer))
        .await
        .expect("an answer")
        .unwrap();
    let status = answer.split(' ').nth(1).expect("a status line");
    let (_, body) = answer.split_once("\r\n\r\n").expect("a body");
    (status.parse().unwrap(), body.to_owned())
}

/// `/readyz`'s status and body.
async fn readiness(ops: SocketAddr) -> (u16, serde_json::Value) {
    let (status, body) = get(ops, "/readyz").await;
    (status, serde_json::from_str(&body).unwrap())
}

async fn until_ready(ops: SocketAddr, ready: bool) -> serde_json::Value {
    let wanted = if ready { 200 } else { 503 };
    let mut found = serde_json::Value::Null;
    until(&format!("readiness is {wanted}"), async || {
        let (status, body) = readiness(ops).await;
        found = body;
        status == wanted
    })
    .await;
    found
}

#[tokio::test(flavor = "multi_thread")]
async fn health_and_metrics_are_outside_auth() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::start(&services).await;
    for tls in [false, true] {
        store.config.ops.tls = tls;
        let server = serve(&store, Seams::default()).await;
        let ops = server.ops_addr();
        let mut asked = store.config.clone();
        asked.ops.address = ops;
        until("reef-store health says ready", async || {
            reef_store::health(&asked)
                .await
                .is_ok_and(|(ready, body)| ready && body.contains("\"ready\":true"))
        })
        .await;
        if !tls {
            assert_eq!(get(ops, "/healthz").await, (200, "ok\n".to_owned()));
            let (status, metrics) = get(ops, "/metrics").await;
            assert_eq!(status, 200);
            assert!(metrics.contains("reef_store_build_info"), "{metrics}");
            for path in ["/", "/readyz/", "/debug"] {
                assert_eq!(get(ops, path).await.0, 404, "{path}");
            }
        }
        // The API port has no such service, with a token or without.
        let token = client::token(&store.config, Scope::Admin).await;
        let channel = client::connect(server.api_addr(), &server.pin())
            .await
            .unwrap();
        for bearer in ["nothing", token.as_str()] {
            let check = "/grpc.health.v1.Health/Check";
            let refused = client::call(&channel, bearer, check).await.unwrap_err();
            assert_eq!(refused.code(), tonic::Code::PermissionDenied);
        }
        server.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn readiness_fails_when_the_database_stops() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let server = serve(&store, Seams::default()).await;
    let ops = server.ops_addr();
    until_ready(ops, true).await;
    let admin = store.admin().await;
    let database = store.name();

    admin
        .batch_execute(&format!(
            "ALTER DATABASE {database} ALLOW_CONNECTIONS false"
        ))
        .await
        .unwrap();
    admin
        .execute(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = $1",
            &[&database],
        )
        .await
        .unwrap();

    until("readiness names the database", async || {
        let (status, body) = readiness(ops).await;
        status == 503 && body["checks"]["database"] == false
    })
    .await;
    assert_eq!(get(ops, "/healthz").await.0, 200, "the process still runs");
    admin
        .batch_execute(&format!("ALTER DATABASE {database} ALLOW_CONNECTIONS true"))
        .await
        .unwrap();
    until_ready(ops, true).await;
    server.shutdown().await;
}

/// A replica goes on serving when a later build has migrated the database.
#[tokio::test(flavor = "multi_thread")]
async fn readiness_survives_a_newer_migration() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let server = serve(&store, Seams::default()).await;
    let ops = server.ops_addr();
    until_ready(ops, true).await;
    let sql = store.sql().await;

    sql.batch_execute(
        "INSERT INTO schema_migrations VALUES (999, '0999_later', 'x', clock_timestamp())",
    )
    .await
    .unwrap();
    // Two looks at the database.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(readiness(ops).await.0, 200);

    // One of this build's gone is another matter.
    sql.batch_execute("DELETE FROM schema_migrations WHERE version = 1")
        .await
        .unwrap();
    let body = until_ready(ops, false).await;
    assert_eq!(body["checks"]["migrations"], false, "{body}");
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn metrics_carry_no_repository_or_token_label() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let token = client::token(&store.config, Scope::Admin).await;
    let server = serve(&store, Seams::default()).await;
    let channel = client::connect(server.api_addr(), &server.pin())
        .await
        .unwrap();
    let mut id = String::new();
    until("a repository is created", async || {
        let made = client::create(&channel, &token, "secret-project").await;
        made.is_ok_and(|made| {
            id = made.repository.expect("a repository").id;
            true
        })
    })
    .await;
    client::get(&channel, &token, &id).await.unwrap();
    client::store_info(&channel, "reef_0000000000000000_guess")
        .await
        .unwrap_err();

    let (_, metrics) = get(server.ops_addr(), "/metrics").await;

    for (name, value) in [
        ("rpc_requests_total", "GetRepository"),
        ("rpc_requests_total", "PermissionDenied"),
        ("auth_refusals_total", "unknown"),
        ("connections ", ""),
    ] {
        let line = format!("reef_store_{name}");
        assert!(
            metrics
                .lines()
                .any(|found| found.starts_with(&line) && found.contains(value)),
            "no {line} with {value}:\n{metrics}"
        );
    }
    let token_id = token.split('_').nth(1).unwrap();
    for private in ["secret-project", &id, token_id, "127.0.0.1"] {
        assert!(!metrics.contains(private), "{private} is on the port");
    }
    server.shutdown().await;
}

/// A replica that may not write still serves reads, so it stays ready.
#[tokio::test(flavor = "multi_thread")]
async fn readiness_reports_owner_valid_without_failing() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let by_hand = Seams::default().with_timings(Timings {
        replica: Knobs {
            background: false,
            ..BY_HAND
        },
        ..Timings::default()
    });
    let server = serve(&store, by_hand).await;
    let ops = server.ops_addr();

    let body = until_ready(ops, true).await;
    assert_eq!(body["owner_valid"], false, "{body}");

    server.store().hooks().beat().await;
    server.store().hooks().poll().await;
    let body = until_ready(ops, true).await;
    assert_eq!(body["owner_valid"], true, "{body}");
    server.shutdown().await;
}

/// One address cannot hold the port's connections, and a silent one is closed.
#[tokio::test(flavor = "multi_thread")]
async fn one_address_holds_few_ops_connections_and_not_for_long() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let server = serve(&store, Seams::default()).await;
    let ops = server.ops_addr();
    let mut silent = Vec::new();
    for _ in 0..8 {
        silent.push(TcpStream::connect(ops).await.unwrap());
    }
    let mut byte = [0_u8; 1];

    let mut over = TcpStream::connect(ops).await.unwrap();
    let read = timeout(Duration::from_secs(5), over.read(&mut byte))
        .await
        .expect("the ninth is closed at once");
    assert_eq!(read.unwrap_or(0), 0);

    let read = timeout(Duration::from_secs(20), silent[0].read(&mut byte))
        .await
        .expect("a silent one is closed");
    assert_eq!(read.unwrap_or(0), 0);
    assert_eq!(get(ops, "/healthz").await.0, 200);
    server.shutdown().await;
}
