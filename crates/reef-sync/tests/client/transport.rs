//! A connection that drops or changes under the client.

use std::sync::Arc;
use std::time::Duration;

use reef_api::store::auth::Scope;
use reef_store_testing::MemoryStore;
use reef_sync::{ObjectState, PositionBook, Repository, SyncError};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::time::Instant;

use crate::fake::{Fake, Script};
use crate::proxy::{Proxy, Tripwire};
use crate::support::{TOKEN, bookmark, bookmarks, commit, connect, ticker, upload};

/// A repository reached over a wire that can be cut, and the same one
/// reached directly.
pub(crate) struct Wired {
    pub(crate) memory: MemoryStore,
    pub(crate) proxy: Arc<Proxy>,
    pub(crate) repository: Repository,
    pub(crate) positions: Arc<Tripwire>,
    pub(crate) direct: Repository,
}

pub(crate) async fn wired() -> Wired {
    ticker();
    let memory = MemoryStore::builder()
        .token(TOKEN, Scope::Admin)
        .start()
        .await
        .expect("a store");
    let endpoint = memory.endpoint();
    let proxy = Arc::new(Proxy::start(&endpoint.url).await);
    let store = connect(&endpoint.url, &endpoint.pin).await;
    let id = store
        .create_repository("sync", "main")
        .await
        .expect("created")
        .id;
    let direct = store
        .repository(&id, Arc::new(Tripwire::default()))
        .await
        .expect("opened");
    let positions = Arc::new(Tripwire::default());
    let repository = connect(&proxy.url, &endpoint.pin)
        .await
        .repository(&id, Arc::clone(&positions) as Arc<dyn PositionBook>)
        .await
        .expect("opened");
    Wired {
        memory,
        proxy,
        repository,
        positions,
        direct,
    }
}

/// Waits until `ready` holds.
pub(crate) async fn until(mut ready: impl AsyncFnMut() -> bool) {
    while !ready().await {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A store ends a call after 30 s with an answer of its own, which the client
/// waits long enough to read.
///
/// The clock is paused only while the store holds the call: a paused clock
/// runs ahead of bytes crossing a socket, and past the client's limit.
#[tokio::test]
async fn a_call_waits_longer_than_the_store_takes_to_give_up() {
    let wired = wired().await;
    let (held, release) = wired.memory.hold_call(1);
    let before = wired.memory.calls().len();
    let repository = wired.direct.clone();
    let call = tokio::spawn(async move { repository.info().await });
    held.await.expect("the store has the call");

    tokio::time::pause();
    tokio::time::sleep(Duration::from_secs(32)).await;
    tokio::time::resume();
    release.send(()).ok();

    call.await.unwrap().expect("the one call is answered");
    assert_eq!(wired.memory.calls().len(), before + 1, "it was sent again");
}

#[tokio::test(start_paused = true)]
async fn a_call_whose_connection_drops_is_sent_again() {
    let wired = wired().await;
    wired.proxy.swallow_answers();
    let repository = wired.repository.clone();
    let call = tokio::spawn(async move { repository.check_objects(&[commit(1).0]).await });
    until(async || wired.proxy.swallowed() > 0).await;
    wired.proxy.cut();
    let states = call.await.expect("joined").expect("asked again");
    assert_eq!(states, [ObjectState::Missing]);
}

#[tokio::test(start_paused = true)]
async fn an_update_whose_answer_the_connection_drops_is_found_in_the_log() {
    let wired = wired().await;
    let [a] = upload(&wired.direct, [1]).await;
    let proxy = Arc::clone(&wired.proxy);
    wired.positions.at_read(2, move || proxy.swallow_answers());
    let repository = wired.repository.clone();
    let call = tokio::spawn(async move {
        repository
            .update_refs(&[bookmark("main", None, Some(a))], "", "")
            .await
    });
    until(async || !bookmarks(&wired.direct).await.is_empty()).await;
    wired.proxy.cut();
    let updated = call.await.expect("joined").expect("found");
    let operations = wired.direct.list_store_operations(0).await.expect("listed");
    assert_eq!(updated.operation.as_ref(), operations.last());
}

#[tokio::test(start_paused = true)]
async fn an_update_the_connection_never_delivers_is_sent_again() {
    let wired = wired().await;
    let [a] = upload(&wired.direct, [1]).await;
    let proxy = Arc::clone(&wired.proxy);
    wired.positions.at_read(2, move || proxy.swallow_requests());
    let repository = wired.repository.clone();
    let call = tokio::spawn(async move {
        repository
            .update_refs(&[bookmark("main", None, Some(a))], "", "")
            .await
    });
    until(async || wired.proxy.swallowed() > 0).await;
    assert_eq!(bookmarks(&wired.direct).await, []);
    wired.proxy.cut();
    let updated = call.await.expect("joined").expect("sent again");
    assert!(updated.operation.is_some());
    assert_eq!(bookmarks(&wired.direct).await, [("main".to_owned(), a)]);
}

#[tokio::test(start_paused = true)]
async fn a_certificate_refused_on_reconnect_is_final() {
    let wired = wired().await;
    let impostor = Fake::start(Script::default()).await;
    wired.proxy.retarget(&impostor.url);
    wired.proxy.cut();
    tokio::time::sleep(Duration::from_secs(1)).await;
    // A handshake is timed on the real clock.
    tokio::time::resume();
    let started = Instant::now();
    let error = wired
        .repository
        .check_objects(&[commit(1).0])
        .await
        .expect_err("another key");
    let SyncError::Tls { reason, .. } = &error else {
        panic!("{error:?}");
    };
    assert!(reason.contains(&impostor.pin), "{reason}");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(impostor.seen.tokens.lock().expect("unpoisoned").is_empty());
}

/// Only a refused certificate is final: a handshake that breaks off some
/// other way can work next time.
#[tokio::test(start_paused = true)]
async fn a_handshake_that_fails_without_a_certificate_is_tried_again() {
    let wired = wired().await;
    let store = wired.memory.endpoint().url;
    let other = TcpListener::bind(("127.0.0.1", 0)).await.expect("bound");
    let url = format!("https://{}", other.local_addr().expect("an address"));
    let proxy = Arc::clone(&wired.proxy);
    let answered = tokio::spawn(async move {
        let (mut client, _) = other.accept().await.expect("accepted");
        proxy.retarget(&store);
        client
            .write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n")
            .await
            .expect("written");
        // Held until the client has read it and closed.
        let _ = client.read_to_end(&mut Vec::new()).await;
    });
    wired.proxy.retarget(&url);
    wired.proxy.cut();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let states = wired
        .repository
        .check_objects(&[commit(1).0])
        .await
        .expect("tried again");
    assert_eq!(states, [ObjectState::Missing]);
    answered.await.expect("asked once");
}

#[tokio::test(start_paused = true)]
async fn a_certificate_refused_while_an_update_is_settled_leaves_it_unknown() {
    let wired = wired().await;
    let [a] = upload(&wired.direct, [1]).await;
    let impostor = Fake::start(Script::default()).await;
    let proxy = Arc::clone(&wired.proxy);
    wired.positions.at_read(2, move || proxy.swallow_answers());
    let repository = wired.repository.clone();
    let call = tokio::spawn(async move {
        repository
            .update_refs(&[bookmark("main", None, Some(a))], "", "")
            .await
    });
    until(async || !bookmarks(&wired.direct).await.is_empty()).await;
    wired.proxy.retarget(&impostor.url);
    // A handshake is timed on the real clock.
    tokio::time::resume();
    wired.proxy.cut();
    let started = Instant::now();
    let error = call.await.expect("joined").expect_err("cannot be settled");
    assert!(
        matches!(&error, SyncError::OutcomeUnknown { cause } if matches!(**cause, SyncError::Tls { .. })),
        "{error:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(5));
    drop(wired.memory);
}
