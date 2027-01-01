//! What is sent again, how long for, and how long connecting may take.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use reef_store_core::errors::{exhausted, unavailable_cause};
use reef_sync::{Store, SyncError};
use tokio::net::TcpListener;
use tokio::time::Instant;

use crate::fake::{Script, fail, ok};
use crate::positions::open;
use crate::support::{commit, credential, remote, ticker};

/// Every `CheckObjects` answers `status()` for the first `failures` calls.
fn failing(failures: u64, status: fn() -> tonic::Status) -> (Script, Arc<AtomicU64>) {
    let asked = Arc::new(AtomicU64::new(0));
    let count = Arc::clone(&asked);
    let script = Script {
        check_objects: Box::new(move |request| {
            if count.fetch_add(1, Ordering::SeqCst) < failures {
                fail(status())
            } else {
                ok(reef_api::store::v1::CheckObjectsResponse {
                    states: vec![1; request.ids.len()],
                    ..Default::default()
                })
            }
        }),
        ..Script::default()
    };
    (script, asked)
}

#[tokio::test(start_paused = true)]
async fn a_store_that_stays_unavailable_is_given_up_after_two_minutes() {
    let (script, asked) = failing(u64::MAX, || unavailable_cause("not_owner", 0));
    let (_fake, repository) = open(script).await;
    let started = Instant::now();
    let answer = tokio::time::timeout(
        Duration::from_secs(600),
        repository.check_objects(&[commit(1).0]),
    )
    .await
    .expect("given up, not waited for");
    let waited = started.elapsed();
    assert!(
        matches!(answer, Err(SyncError::Unavailable(_))),
        "{answer:?}"
    );
    assert!(
        waited >= Duration::from_secs(120) && waited <= Duration::from_secs(150),
        "{waited:?}"
    );
    assert!(asked.load(Ordering::SeqCst) > 5);
}

#[tokio::test(start_paused = true)]
async fn retry_after_is_honoured_up_to_thirty_seconds() {
    for (status, least, most) in [
        (
            (|| unavailable_cause("busy", 5_000)) as fn() -> tonic::Status,
            5,
            30,
        ),
        (|| unavailable_cause("busy", 600_000), 30, 60),
    ] {
        // The upper bounds are wide: the paused clock also runs while the
        // two attempts cross the socket.
        let (script, _) = failing(1, status);
        let (_fake, repository) = open(script).await;
        let started = Instant::now();
        repository
            .check_objects(&[commit(1).0])
            .await
            .expect("checked on the second attempt");
        let waited = started.elapsed();
        assert!(
            waited >= Duration::from_secs(least) && waited < Duration::from_secs(most),
            "{waited:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_quota_that_clears_is_waited_for() {
    let (script, asked) = failing(2, || exhausted("partial_bytes", 1_000));
    let (_fake, repository) = open(script).await;
    repository
        .check_objects(&[commit(1).0])
        .await
        .expect("checked");
    assert_eq!(asked.load(Ordering::SeqCst), 3);
}

// In real time, because a paused clock also runs while bytes cross loopback.
#[tokio::test]
async fn a_quota_over_unreferenced_objects_is_not_waited_for() {
    let asked = Arc::new(AtomicU64::new(0));
    let count = Arc::clone(&asked);
    let (_fake, repository) = open(Script {
        put_objects: Box::new(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            fail(exhausted("unanchored_objects", 30_000))
        }),
        ..Script::default()
    })
    .await;
    // A client that waits as the store asks takes 30 s on any machine.
    let error = tokio::time::timeout(
        Duration::from_secs(20),
        repository.put_objects(&[commit(1).1]),
    )
    .await
    .expect("answered without the store's wait")
    .expect_err("full");
    assert!(
        matches!(&error, SyncError::UnanchoredQuota { limit } if limit == "unanchored_objects"),
        "{error:?}"
    );
    assert_eq!(asked.load(Ordering::SeqCst), 1, "it was sent again");
}

#[tokio::test(start_paused = true)]
async fn a_peer_that_never_speaks_tls_is_given_up_after_thirty_seconds() {
    ticker();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bound");
    let url = format!("https://{}", listener.local_addr().expect("an address"));
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            held.push(stream);
        }
    });
    let remote = remote(&url, &format!("sha256:{}", "0".repeat(64)));
    let credential = credential(&remote);
    let started = Instant::now();
    let answer = tokio::time::timeout(
        Duration::from_secs(600),
        Store::connect(&remote, &credential),
    )
    .await
    .expect("given up, not waited for");
    assert!(
        matches!(&answer, Err(SyncError::Connect { source, .. })
            if source.kind() == std::io::ErrorKind::TimedOut),
        "{answer:?}"
    );
    let waited = started.elapsed();
    assert!(
        waited >= Duration::from_secs(30) && waited <= Duration::from_secs(31),
        "{waited:?}"
    );
}
