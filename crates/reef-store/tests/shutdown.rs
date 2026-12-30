//! How a server stops (ADR 0129 decision 14): draining on SIGTERM, and on its
//! own when one of its loops ends.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    reason = "test helpers outside #[test] fns: a panic is the failure report, and a skip is said on stdout"
)]

mod support;

use std::io::{BufRead as _, BufReader};
use std::net::SocketAddr;
use std::ops::Range;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use hyper::body::Bytes;
use reef_api::store::auth::Scope;
use reef_store::bucket::{Bucket, BucketError, Condition, Key, List, ListPage, Put};
use reef_store::testing::{Knobs, Timings};
use reef_store::{Seams, Server};
use support::TestServices;
use support::client;
use support::store::{Held, TestStore, until};
use tokio::time::timeout;
use tonic::transport::Channel;

/// `reef-store serve` as a process, killed with the test that leaves it.
struct Served {
    child: Child,
    address: SocketAddr,
    pin: String,
}

impl Drop for Served {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Served {
    fn start(store: &TestStore) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_reef-store"))
            .arg("--config")
            .arg(store.config_file())
            .arg("serve")
            .env_remove("RUST_LOG")
            .env_remove("REEF_LOG")
            .env_remove("REEF_LOG_FORMAT")
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut log = BufReader::new(child.stderr.take().unwrap()).lines();
        let said = log
            .by_ref()
            .map(Result::unwrap)
            .find_map(|line| {
                let event: serde_json::Value = serde_json::from_str(&line).ok()?;
                (event["message"] == "serving").then_some(event)
            })
            .expect("the server says where it serves");
        // The pipe is read to its end, so that the server never waits for it.
        std::thread::spawn(move || log.for_each(drop));
        Self {
            child,
            address: said["address"].as_str().unwrap().parse().unwrap(),
            pin: said["pin"].as_str().unwrap().to_owned(),
        }
    }

    async fn connect(&self) -> Result<Channel, tonic::transport::Error> {
        client::connect(self.address, &self.pin).await
    }

    fn terminate(&self) {
        let sent = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .unwrap();
        assert!(sent.success());
    }

    async fn exit_code(&mut self) -> Option<i32> {
        let mut status = None;
        until("the server exits", async || {
            status = self.child.try_wait().unwrap();
            status.is_some()
        })
        .await;
        status.unwrap().code()
    }
}

/// A server with one call in it, a `CreateRepository` whose commit waits for
/// the test.
async fn serving_a_held_call(
    store: &TestStore,
) -> (
    Served,
    String,
    Held,
    tokio::task::JoinHandle<Result<(), tonic::Status>>,
) {
    let token = client::token(&store.config, Scope::Admin).await;
    let server = Served::start(store);
    let channel = server.connect().await.unwrap();
    until("the server owns its bucket", async || {
        client::create(&channel, &token, "first").await.is_ok()
    })
    .await;
    store
        .sql()
        .await
        .batch_execute(
            "CREATE FUNCTION wait_for_the_test() RETURNS trigger LANGUAGE plpgsql AS
                 $$ BEGIN
                     SET LOCAL lock_timeout = 0;
                     PERFORM pg_advisory_xact_lock(7, 7);
                     RETURN NULL;
                 END $$;
             CREATE CONSTRAINT TRIGGER held AFTER INSERT ON repositories
                 DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION wait_for_the_test();",
        )
        .await
        .unwrap();
    let held = store.hold("SELECT pg_advisory_xact_lock(7, 7)").await;
    let call = tokio::spawn({
        let (channel, token) = (channel, token.clone());
        async move { client::create(&channel, &token, "held").await.map(drop) }
    });
    store.until_blocked(1).await;
    (server, token, held, call)
}

#[tokio::test(flavor = "multi_thread")]
async fn sigterm_drains_then_exits_zero() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::start(&services).await;
    store.config.shutdown.drain = Duration::from_secs(3);
    store.config.shutdown.grace = Duration::from_secs(20);
    let (mut server, token, held, call) = serving_a_held_call(&store).await;

    server.terminate();

    // For `shutdown.drain` it goes on accepting.
    let during = server.connect().await.expect("still accepting");
    client::store_info(&during, &token).await.unwrap();
    until("it stops accepting", async || {
        server.connect().await.is_err()
    })
    .await;
    assert!(!call.is_finished(), "the call in flight was not waited for");
    held.commit().await;
    call.await.unwrap().expect("the call in flight completes");
    assert_eq!(server.exit_code().await, Some(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_still_in_flight_after_the_grace_is_ended() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::start(&services).await;
    store.config.shutdown.grace = Duration::from_secs(1);
    let (mut server, _, held, call) = serving_a_held_call(&store).await;

    server.terminate();

    let ended = timeout(Duration::from_secs(20), call)
        .await
        .expect("the call is ended")
        .unwrap();
    ended.expect_err("the call was held past the grace");
    assert_eq!(server.exit_code().await, Some(0));
    held.rollback().await;
}

/// A bucket whose read of the ownership record panics once armed, which ends
/// the loop that renews the lease.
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
        assert!(
            !(self.armed.load(Ordering::SeqCst) && key.as_str().ends_with("meta/owner")),
            "the test's bucket panics"
        );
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
async fn a_loop_that_ends_stops_the_server() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let bucket = Arc::new(Panics {
        inner: store.s3.clone(),
        armed: AtomicBool::new(false),
    });
    let mut seams = Seams::default().with_timings(Timings {
        replica: Knobs {
            poll: Duration::from_millis(100),
            ..Knobs::default()
        },
        ..Timings::default()
    });
    seams.bucket = Some(bucket.clone());
    let server = Server::start(&store.config, seams).await.unwrap();
    let (address, pin) = (server.api_addr(), server.pin());
    client::connect(address, &pin).await.unwrap();

    bucket.armed.store(true, Ordering::SeqCst);
    let ended = timeout(Duration::from_secs(20), server.run(std::future::pending()))
        .await
        .expect("the server stops by itself");

    let ended = ended.expect_err("nobody told it to stop");
    assert_eq!(ended.exit_code(), 1);
    client::connect(address, &pin)
        .await
        .expect_err("it still listens");
}
