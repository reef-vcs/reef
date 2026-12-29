//! A store's epoch and `head_sequence` never go back unnoticed, and answers
//! arriving out of order are not taken for going back.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use reef_store_testing::conformance::Control as _;
use reef_sync::{MemoryPositions, Position, PositionBook, Repository, SyncError};
use tonic::Status;

use crate::fake::{Fake, REPOSITORY, Reply, Script, fail, ok, repository};
use crate::support::{Fixture, apply, bookmark, commit, connect, fixture, ticker, upload};

pub(crate) async fn open_with(fake: &Fake, positions: Arc<MemoryPositions>) -> Repository {
    connect(&fake.url, &fake.pin)
        .await
        .repository(REPOSITORY, positions)
        .await
        .expect("opened")
}

pub(crate) async fn open(script: Script) -> (Fake, Repository) {
    ticker();
    let fake = Fake::start(script).await;
    let repository = open_with(&fake, Arc::default()).await;
    (fake, repository)
}

fn at(epoch: u64, sequence: u64) -> Position {
    Position { epoch, sequence }
}

#[tokio::test(start_paused = true)]
async fn a_listing_of_the_log_moves_the_saved_position_forward() {
    ticker();
    let fake = Fake::start(Script {
        list_store_operations: Box::new(|_| ok(crate::short_log::page(5, Vec::new()))),
        ..Script::default()
    })
    .await;
    let positions = Arc::new(MemoryPositions::default());
    let repository = open_with(&fake, Arc::clone(&positions)).await;
    repository.list_store_operations(0).await.expect("listed");
    assert_eq!(positions.saved().expect("read"), Some(at(1, 5)));
}

#[tokio::test(start_paused = true)]
async fn the_position_of_a_log_that_settled_a_call_is_saved() {
    ticker();
    let (old, new) = (commit(1).0, commit(2).0);
    let ours = crate::short_log::changed(2, "main", Some(old), Some(new));
    let fake = Fake::start(Script {
        get_repository: Box::new(|_| ok(repository(1))),
        update_refs: Box::new(|_| fail(Status::unavailable("lost"))),
        // Further than the head `GetRepository` answered.
        list_store_operations: Box::new(move |_| ok(crate::short_log::page(4, vec![ours.clone()]))),
        ..Script::default()
    })
    .await;
    let positions = Arc::new(MemoryPositions::default());
    let repository = open_with(&fake, Arc::clone(&positions)).await;
    repository
        .update_refs(&[bookmark("main", Some(old), Some(new))], "", "")
        .await
        .expect("applied");
    assert_eq!(positions.saved().expect("read"), Some(at(1, 4)));
}

#[tokio::test(start_paused = true)]
async fn answers_out_of_order_are_not_a_rollback() {
    let calls = AtomicU64::new(0);
    let script = Script {
        get_repository: Box::new(move |_| match calls.fetch_add(1, Ordering::SeqCst) {
            0 => ok(repository(1)),
            // Sent first, answered last, with what the store had then.
            1 => Reply {
                delay: Duration::from_secs(1),
                answer: Ok(repository(2)),
            },
            _ => ok(repository(3)),
        }),
        ..Script::default()
    };
    ticker();
    let fake = Fake::start(script).await;
    let positions = Arc::new(MemoryPositions::default());
    let repository = open_with(&fake, Arc::clone(&positions)).await;
    let first = repository.clone();
    let slow = tokio::spawn(async move { first.info().await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let fast = repository.info().await.expect("the newer answer");
    assert_eq!(fast.position, at(1, 3));
    let slow = slow.await.expect("joined").expect("older, not rolled back");
    assert_eq!(slow.position, at(1, 2));
    assert_eq!(positions.saved().expect("saved"), Some(at(1, 3)));
}

/// A repository with a ref, and the store's state from before it.
async fn moved() -> (Fixture, reef_store_testing::conformance::Snapshot) {
    let fixture = fixture().await;
    let before = fixture.memory.snapshot();
    let [a] = upload(&fixture.repository, [1]).await;
    apply(&fixture.repository, &[bookmark("main", None, Some(a))]).await;
    (fixture, before)
}

#[tokio::test(start_paused = true)]
async fn a_store_going_back_within_an_epoch_is_rolled_back() {
    let (fixture, before) = moved().await;
    fixture.memory.simulate_rollback(&before);
    let rolled_back = |error: SyncError| {
        assert!(
            matches!(error, SyncError::StoreRolledBack { saved, got }
                if saved == at(1, 2) && got == at(1, 1)),
            "{error:?}"
        );
    };
    rolled_back(fixture.repository.info().await.expect_err("info"));
    rolled_back(
        fixture
            .repository
            .list_refs(&[], &[])
            .await
            .expect_err("refs"),
    );
    let update = [bookmark("main", None, Some(commit(1).0))];
    rolled_back(
        fixture
            .repository
            .update_refs(&update, "", "")
            .await
            .expect_err("nothing is sent"),
    );
    // A new handle on the same book, as after a restart, is refused too.
    let book = Arc::clone(&fixture.positions) as Arc<dyn PositionBook>;
    rolled_back(
        fixture
            .store
            .repository(fixture.repository.id(), book)
            .await
            .expect_err("open"),
    );
    assert_eq!(fixture.positions.saved().expect("saved"), Some(at(1, 2)));
}

#[tokio::test(start_paused = true)]
async fn a_restored_store_is_not_believed() {
    let (fixture, before) = moved().await;
    fixture.memory.simulate_restore(before);
    let error = fixture.repository.info().await.expect_err("restored");
    assert!(
        matches!(error, SyncError::StoreRestored { epoch: 2 }),
        "{error:?}"
    );
    // The store itself refuses a subscription that names the old epoch.
    let error = fixture
        .repository
        .subscribe(Some(2), &[], &[])
        .await
        .expect_err("restored");
    assert!(
        matches!(error, SyncError::StoreRestored { epoch: 2 }),
        "{error:?}"
    );
    // One without a cursor names no epoch, and its first frame gives it away.
    let mut subscription = fixture
        .repository
        .subscribe(None, &[], &[])
        .await
        .expect("subscribed");
    assert!(fixture.memory.keepalive_now());
    let error = subscription.next().await.expect_err("restored");
    assert!(
        matches!(error, SyncError::StoreRestored { epoch: 2 }),
        "{error:?}"
    );
    assert_eq!(fixture.positions.saved().expect("saved"), Some(at(1, 2)));
}

#[tokio::test(start_paused = true)]
async fn an_older_epoch_is_rolled_back() {
    ticker();
    let fake = Fake::start(Script::default()).await;
    let positions = Arc::new(MemoryPositions::default());
    positions.advance(at(2, 1)).expect("saved");
    let store = connect(&fake.url, &fake.pin).await;
    let error = store
        .repository(REPOSITORY, positions)
        .await
        .expect_err("an older epoch");
    assert!(
        matches!(error, SyncError::StoreRolledBack { .. }),
        "{error:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_store_going_back_while_a_lost_update_is_settled_stops_it() {
    for restore in [false, true] {
        let (fixture, before) = moved().await;
        let [b] = upload(&fixture.repository, [2]).await;
        // GetRepository, then the UpdateRefs whose answer is lost.
        fixture.memory.lose_answer(2);
        let update = [bookmark("main", Some(commit(1).0), Some(b))];
        let repository = fixture.repository.clone();
        let call = tokio::spawn(async move { repository.update_refs(&update, "", "").await });
        tokio::time::sleep(Duration::from_millis(500)).await;
        if restore {
            fixture.memory.simulate_restore(before);
        } else {
            fixture.memory.simulate_rollback(&before);
        }
        let error = call.await.expect("joined").expect_err("stopped");
        match error {
            SyncError::StoreRestored { epoch: 2 } if restore => {}
            SyncError::StoreRolledBack { .. } if !restore => {}
            error => panic!("restore={restore}: {error:?}"),
        }
    }
}

#[tokio::test(start_paused = true)]
async fn another_repository_than_the_one_asked_for_is_refused() {
    let script = Script {
        get_repository: Box::new(|_| {
            let mut answer = repository(1);
            if let Some(repository) = answer.repository.as_mut() {
                repository.id = "00000000000000bb".to_owned();
            }
            ok(answer)
        }),
        ..Script::default()
    };
    ticker();
    let fake = Fake::start(script).await;
    let store = connect(&fake.url, &fake.pin).await;
    let error = store
        .repository(REPOSITORY, Arc::new(MemoryPositions::default()))
        .await
        .expect_err("another repository");
    assert!(
        matches!(&error, SyncError::WrongRepository { got, .. } if got == "00000000000000bb"),
        "{error:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_subscription_follows_the_log() {
    let (fixture, _) = moved().await;
    let mut subscription = fixture
        .repository
        .subscribe(Some(1), &[], &[])
        .await
        .expect("subscribed");
    let replay = subscription.next().await.expect("a frame").expect("open");
    assert!(!replay.live);
    assert_eq!(replay.head_sequence, 2);
    assert_eq!(replay.operations.len(), 1);
    let [b] = upload(&fixture.repository, [2]).await;
    apply(&fixture.repository, &[bookmark("topic", None, Some(b))]).await;
    let live = subscription.next().await.expect("a frame").expect("open");
    assert!(live.live);
    assert_eq!(live.head_sequence, 3);
    assert_eq!(fixture.positions.saved().expect("saved"), Some(at(1, 3)));
}

#[tokio::test(start_paused = true)]
async fn a_subscription_to_a_store_gone_back_is_rolled_back() {
    let (fixture, before) = moved().await;
    fixture.memory.simulate_rollback(&before);
    let mut subscription = fixture
        .repository
        .subscribe(None, &[], &[])
        .await
        .expect("subscribed");
    assert!(fixture.memory.keepalive_now());
    let error = subscription.next().await.expect_err("behind");
    assert!(
        matches!(error, SyncError::StoreRolledBack { .. }),
        "{error:?}"
    );
    assert_eq!(fixture.positions.saved().expect("saved"), Some(at(1, 2)));
}

#[test]
fn a_saved_position_never_takes_another_epochs() {
    let positions = MemoryPositions::default();
    positions.advance(at(2, 5)).expect("saved");
    for other in [at(1, 9), at(3, 9)] {
        positions.advance(other).expect("ignored");
        assert_eq!(positions.saved().expect("read"), Some(at(2, 5)));
    }
}
