//! `ConfirmObjects`: the holds come back in order whatever the number of ids,
//! and a store that cannot say is not taken to have said anything.

use reef_api::store::v1;
use reef_objects::ObjectId;
use reef_sync::{ObjectHold, SyncError};
use tonic::Status;

use crate::fake::{Script, fail, ok};
use crate::positions::open;
use crate::support::{apply, bookmark, fixture, upload};

/// What a store of an older revision answers a call it does not know.
fn unknown_method() -> Status {
    let detail = reef_api::v1::ErrorDetail {
        kind: reef_api::v1::ErrorKind::Unsupported.into(),
        reason: reef_api::error::UNKNOWN_METHOD.to_owned(),
        ..reef_api::v1::ErrorDetail::default()
    };
    reef_api::error::status(tonic::Code::Unimplemented, "unknown".to_owned(), &detail)
}

#[tokio::test(start_paused = true)]
async fn more_ids_than_one_call_takes_are_answered_in_order() {
    let fixture = fixture().await;
    let [anchored, loose] = upload(&fixture.repository, [1, 2]).await;
    apply(
        &fixture.repository,
        &[bookmark("main", None, Some(anchored))],
    )
    .await;
    let mut ids: Vec<ObjectId> = (0..10_000u32)
        .map(|n| ObjectId::of(&n.to_le_bytes()))
        .collect();
    ids.extend([loose, anchored]);

    let confirmed = fixture
        .repository
        .confirm_objects(&ids)
        .await
        .expect("answered")
        .expect("served");

    assert_eq!(confirmed.holds.len(), ids.len());
    assert_eq!(confirmed.holds[..10_000], [ObjectHold::Missing; 10_000]);
    assert_eq!(
        confirmed.holds[10_000..],
        [ObjectHold::Temporary, ObjectHold::Anchored]
    );
    assert_eq!(confirmed.position.epoch, 1);
    assert_eq!(confirmed.position.sequence, 2);
}

#[tokio::test(start_paused = true)]
async fn a_restored_store_is_not_believed() {
    let fixture = fixture().await;
    let before = fixture.memory.snapshot();
    let [id] = upload(&fixture.repository, [1]).await;
    fixture.memory.simulate_restore(before);

    let error = fixture
        .repository
        .confirm_objects(&[id])
        .await
        .expect_err("refused");

    assert!(
        matches!(error, SyncError::StoreRestored { epoch: 2 }),
        "{error}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_store_that_cannot_say_answers_nothing() {
    let id = ObjectId::of(b"held locally");
    // Older than the call, and not serving it yet.
    for status in [unknown_method(), Status::unimplemented("")] {
        let (_fake, repository) = open(Script {
            confirm_objects: Box::new(move |_| fail(status.clone())),
            ..Script::default()
        })
        .await;
        assert_eq!(repository.confirm_objects(&[id]).await.expect("told"), None);
    }
}

#[tokio::test(start_paused = true)]
async fn an_answer_for_another_number_of_ids_is_refused() {
    let (_fake, repository) = open(Script {
        confirm_objects: Box::new(|_| {
            ok(v1::ConfirmObjectsResponse {
                holds: vec![v1::ObjectHold::Anchored.into(); 2],
                epoch: 1,
                head_sequence: 1,
            })
        }),
        ..Script::default()
    })
    .await;

    let error = repository
        .confirm_objects(&[ObjectId::of(b"one")])
        .await
        .expect_err("refused");

    assert!(matches!(error, SyncError::Protocol(_)), "{error}");
}
