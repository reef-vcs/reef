//! An `UpdateRefs` with no usable answer is settled from the store's log.

use std::time::Duration;

use reef_api::store::v1;
use reef_objects::ObjectId;
use reef_store_testing::MemoryStore;
use reef_sync::{RefKey, RefUpdate, Repository, SyncError};
use tokio::sync::oneshot;

use crate::support::{Fixture, apply, bookmark, bookmarks, connect, fixture, upload};

// `update_refs` makes these unary calls in order: GetRepository, UpdateRefs,
// and after an unclear answer GetRepository and ListStoreOperations.
const UPDATE: usize = 2;
const READ_LOG: usize = 4;

/// How long [`faulted_then`] may take. A limit against hanging, counted by a
/// thread: the paused clock runs ahead of a socket.
const HANG: Duration = Duration::from_mins(1);

/// `wait`, or a panic that names it once `limit` is over.
async fn before<T>(
    limit: &mut oneshot::Receiver<()>,
    what: &str,
    wait: impl Future<Output = T>,
) -> T {
    tokio::select! {
        done = wait => done,
        _ = limit => panic!("waited {HANG:?} for {what}"),
    }
}

/// What happens to the first `UpdateRefs`.
#[derive(Clone, Copy)]
enum Fault {
    /// Applied, and its answer lost.
    AnswerLost,
    /// Never reaches the store.
    NotSent,
}

/// Runs `update` with its first request faulted, and `after` run by another
/// client once this one, its failed answer's wait over, asks the store again.
async fn faulted_then(
    fixture: &Fixture,
    fault: Fault,
    update: &[RefUpdate],
    after: &[RefUpdate],
) -> Result<Option<u64>, SyncError> {
    let other = other(&fixture.memory, fixture.repository.id()).await;
    match fault {
        Fault::AnswerLost => fixture.memory.lose_answer(UPDATE),
        Fault::NotSent => fixture.memory.refuse_call(UPDATE),
    }
    let (held, release) = fixture.memory.hold_call(UPDATE + 1);
    let (expired, mut limit) = oneshot::channel();
    std::thread::spawn(move || {
        std::thread::sleep(HANG);
        let _ = expired.send(());
    });
    let first = update.to_vec();
    let repository = fixture.repository.clone();
    let call = tokio::spawn(async move { repository.update_refs(&first, "", "").await });
    before(&mut limit, "the call after the faulted one", held)
        .await
        .expect("held");
    // The other client's calls cross a socket, which a paused clock outruns.
    tokio::time::resume();
    if !after.is_empty() {
        apply(&other, after).await;
    }
    release.send(()).ok();
    before(&mut limit, "the update to end", call)
        .await
        .expect("joined")
        .map(|updated| updated.operation.map(|operation| operation.sequence))
}

/// A second client of the same repository.
async fn other(memory: &MemoryStore, id: &str) -> Repository {
    let endpoint = memory.endpoint();
    connect(&endpoint.url, &endpoint.pin)
        .await
        .repository(
            id,
            std::sync::Arc::new(reef_sync::MemoryPositions::default()),
        )
        .await
        .expect("opened")
}

async fn moved_to(fixture: &Fixture) -> Vec<(String, ObjectId)> {
    bookmarks(&fixture.repository).await
}

fn named(refs: &[(&str, ObjectId)]) -> Vec<(String, ObjectId)> {
    refs.iter()
        .map(|(name, id)| ((*name).to_owned(), *id))
        .collect()
}

#[tokio::test(start_paused = true)]
async fn a_lost_answer_never_undoes_a_revert() {
    // Applied, answer lost, reverted by another client: success, not resent.
    let fixture = fixture().await;
    let [a, b] = upload(&fixture.repository, [1, 2]).await;
    apply(&fixture.repository, &[bookmark("main", None, Some(a))]).await;
    let sequence = faulted_then(
        &fixture,
        Fault::AnswerLost,
        &[bookmark("main", Some(a), Some(b))],
        &[bookmark("main", Some(b), Some(a))],
    )
    .await
    .expect("the call was applied");
    assert_eq!(sequence, Some(3), "the operation that applied it");
    assert_eq!(moved_to(&fixture).await, named(&[("main", a)]));
}

#[tokio::test(start_paused = true)]
async fn a_lost_request_is_sent_again() {
    let fixture = fixture().await;
    let [a, b] = upload(&fixture.repository, [1, 2]).await;
    apply(&fixture.repository, &[bookmark("main", None, Some(a))]).await;
    fixture.memory.refuse_call(UPDATE);
    apply(&fixture.repository, &[bookmark("main", Some(a), Some(b))]).await;
    assert_eq!(moved_to(&fixture).await, named(&[("main", b)]));
}

#[tokio::test(start_paused = true)]
async fn a_lost_answer_of_a_created_then_deleted_ref_does_not_create_it_again() {
    let fixture = fixture().await;
    let [a] = upload(&fixture.repository, [1]).await;
    faulted_then(
        &fixture,
        Fault::AnswerLost,
        &[bookmark("topic", None, Some(a))],
        &[bookmark("topic", Some(a), None)],
    )
    .await
    .expect("the call was applied");
    assert_eq!(moved_to(&fixture).await, named(&[]));
}

#[tokio::test(start_paused = true)]
async fn a_lost_request_to_create_a_ref_is_sent_again() {
    let fixture = fixture().await;
    let [a] = upload(&fixture.repository, [1]).await;
    fixture.memory.refuse_call(UPDATE);
    apply(&fixture.repository, &[bookmark("topic", None, Some(a))]).await;
    assert_eq!(moved_to(&fixture).await, named(&[("topic", a)]));
}

/// A push's last call: one ref moved, its staging refs deleted.
async fn several(fixture: &Fixture) -> ([ObjectId; 2], Vec<RefUpdate>) {
    let [a, b] = upload(&fixture.repository, [1, 2]).await;
    apply(
        &fixture.repository,
        &[
            bookmark("main", None, Some(a)),
            bookmark("staging", None, Some(b)),
        ],
    )
    .await;
    let update = vec![
        bookmark("main", Some(a), Some(b)),
        bookmark("staging", Some(b), None),
    ];
    ([a, b], update)
}

#[tokio::test(start_paused = true)]
async fn a_lost_answer_for_several_refs_is_success_even_when_one_moved_again() {
    let fixture = fixture().await;
    let ([a, b], update) = several(&fixture).await;
    let back = [bookmark("main", Some(b), Some(a))];
    faulted_then(&fixture, Fault::AnswerLost, &update, &back)
        .await
        .expect("the call was applied");
    assert_eq!(moved_to(&fixture).await, named(&[("main", a)]));
}

#[tokio::test(start_paused = true)]
async fn a_lost_request_for_several_refs_is_sent_again() {
    let fixture = fixture().await;
    let ([_, b], update) = several(&fixture).await;
    fixture.memory.refuse_call(UPDATE);
    apply(&fixture.repository, &update).await;
    assert_eq!(moved_to(&fixture).await, named(&[("main", b)]));
}

#[tokio::test(start_paused = true)]
async fn another_writer_of_one_of_the_refs_is_ref_moved_and_nothing_is_sent_again() {
    let fixture = fixture().await;
    let ([a, b], update) = several(&fixture).await;
    // The request never reaches the store, and another client deletes one of
    // its refs before the log is read.
    let delete = [bookmark("staging", Some(b), None)];
    let error = faulted_then(&fixture, Fault::NotSent, &update, &delete)
        .await
        .expect_err("a ref moved");
    assert!(
        matches!(&error, SyncError::RefMoved { moved } if moved == "bookmark:staging"),
        "{error:?}"
    );
    assert_eq!(moved_to(&fixture).await, named(&[("main", a)]));
}

/// A call with one update that changes nothing beside one that does.
async fn mixed(fixture: &Fixture) -> ([ObjectId; 2], Vec<RefUpdate>) {
    let [a, b] = upload(&fixture.repository, [1, 2]).await;
    apply(
        &fixture.repository,
        &[
            bookmark("kept", None, Some(a)),
            bookmark("main", None, Some(a)),
        ],
    )
    .await;
    let update = vec![
        bookmark("kept", Some(a), Some(a)),
        bookmark("main", Some(a), Some(b)),
    ];
    ([a, b], update)
}

#[tokio::test(start_paused = true)]
async fn an_applied_call_with_an_update_that_changes_nothing_is_not_ref_moved() {
    let fixture = fixture().await;
    let ([a, b], update) = mixed(&fixture).await;
    faulted_then(&fixture, Fault::AnswerLost, &update, &[])
        .await
        .expect("applied");
    assert_eq!(moved_to(&fixture).await, named(&[("kept", a), ("main", b)]));
}

#[tokio::test(start_paused = true)]
async fn a_call_that_changes_nothing_records_nothing_and_is_sent_again() {
    let fixture = fixture().await;
    let [a] = upload(&fixture.repository, [1]).await;
    apply(&fixture.repository, &[bookmark("main", None, Some(a))]).await;
    fixture.memory.lose_answer(UPDATE);
    let updated = fixture
        .repository
        .update_refs(&[bookmark("main", Some(a), Some(a))], "", "")
        .await
        .expect("already holds");
    assert_eq!(updated.operation, None);
}

#[tokio::test(start_paused = true)]
async fn a_log_that_cannot_be_read_leaves_the_outcome_unknown() {
    let fixture = fixture().await;
    let [a] = upload(&fixture.repository, [1]).await;
    fixture.memory.lose_answer(UPDATE);
    // Every attempt at the log is refused for the whole budget.
    for nth in READ_LOG..READ_LOG + 100 {
        fixture.memory.refuse_call(nth);
    }
    let error = fixture
        .repository
        .update_refs(&[bookmark("main", None, Some(a))], "", "")
        .await
        .expect_err("unknown");
    assert!(
        matches!(&error, SyncError::OutcomeUnknown { cause } if matches!(**cause, SyncError::Unavailable(_))),
        "{error:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_refused_update_is_the_stores_answer() {
    let fixture = fixture().await;
    let [a, b] = upload(&fixture.repository, [1, 2]).await;
    apply(&fixture.repository, &[bookmark("main", None, Some(a))]).await;
    let error = fixture
        .repository
        .update_refs(&[bookmark("main", Some(b), None)], "", "")
        .await
        .expect_err("moved");
    assert!(matches!(error, SyncError::RefMoved { .. }), "{error:?}");
    let absent = crate::support::commit(9).0;
    let error = fixture
        .repository
        .update_refs(&[bookmark("main", Some(a), Some(absent))], "", "")
        .await
        .expect_err("missing");
    assert!(
        matches!(&error, SyncError::ObjectsMissing { missing, missing_count: 1, .. } if missing == &[absent]),
        "{error:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_visibility_change_that_did_not_happen_is_not_reported_as_applied() {
    let fixture = fixture().await;
    let [a, b] = upload(&fixture.repository, [1, 2]).await;
    let change = |expected, visibility| RefUpdate {
        key: RefKey::ChangeId("01".repeat(16)),
        expected,
        new: Some(a),
        visibility,
    };
    apply(
        &fixture.repository,
        &[
            bookmark("main", None, Some(a)),
            change(None, v1::Visibility::Unspecified),
        ],
    )
    .await;
    // Another client makes the call's move of `main` and nothing else.
    let ended = faulted_then(
        &fixture,
        Fault::NotSent,
        &[
            bookmark("main", Some(a), Some(b)),
            change(Some(a), v1::Visibility::Private),
        ],
        &[bookmark("main", Some(a), Some(b))],
    )
    .await;
    assert!(
        matches!(ended, Err(SyncError::RefMoved { .. })),
        "{ended:?}"
    );
}
