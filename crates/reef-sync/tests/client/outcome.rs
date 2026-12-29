//! What the caller is told once an `UpdateRefs` has gone out: it never reads
//! "not applied" unless the store said so.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use reef_api::store::v1;
use reef_store_testing::MemoryStore;
use reef_sync::{PositionBook, RefKey, RefUpdate, SyncError, Updated};
use tonic::{Code, Status};

use crate::fake::{Fake, REPOSITORY, Reply, Script, fail, ok, repository};
use crate::positions::open;
use crate::proxy::Tripwire;
use crate::short_log::{changed, page};
use crate::support::{TOKEN, bookmark, commit, connect, ticker, upload};

fn move_main() -> RefUpdate {
    bookmark("main", Some(commit(1).0), Some(commit(2).0))
}

fn moved(sequence: u64) -> v1::StoreOperation {
    changed(sequence, "main", Some(commit(1).0), Some(commit(2).0))
}

fn cause(ended: &Result<Updated, SyncError>) -> &SyncError {
    match ended {
        Err(SyncError::OutcomeUnknown { cause }) => cause,
        other => panic!("{other:?}"),
    }
}

/// A store whose first `UpdateRefs` answer is lost, whose second is `resend`,
/// and whose log holds what `log` says for the number of requests so far.
async fn resent(
    resend: impl Fn() -> Result<v1::UpdateRefsResponse, Status> + Send + Sync + 'static,
    log: impl Fn(u64) -> Result<v1::ListStoreOperationsResponse, Status> + Send + Sync + 'static,
) -> (Result<Updated, SyncError>, u64) {
    let sent = Arc::new(AtomicU64::new(0));
    let (count, seen, head) = (Arc::clone(&sent), Arc::clone(&sent), Arc::clone(&sent));
    let script = Script {
        get_repository: Box::new(move |_| {
            ok(repository(if head.load(Ordering::SeqCst) < 2 {
                1
            } else {
                2
            }))
        }),
        update_refs: Box::new(move |_| {
            if count.fetch_add(1, Ordering::SeqCst) == 0 {
                return fail(Status::unavailable("lost"));
            }
            Reply {
                delay: Duration::ZERO,
                answer: resend(),
            }
        }),
        list_store_operations: Box::new(move |_| Reply {
            delay: Duration::ZERO,
            answer: log(seen.load(Ordering::SeqCst)),
        }),
        ..Script::default()
    };
    let (_fake, repository) = open(script).await;
    let ended = repository.update_refs(&[move_main()], "", "").await;
    (ended, sent.load(Ordering::SeqCst))
}

#[expect(clippy::unnecessary_wraps, reason = "passed where a store may refuse")]
fn nothing_then_ours(sent: u64) -> Result<v1::ListStoreOperationsResponse, Status> {
    Ok(if sent < 2 {
        page(1, Vec::new())
    } else {
        page(2, vec![moved(2)])
    })
}

fn denied() -> Result<v1::UpdateRefsResponse, Status> {
    Err(Status::permission_denied("the token was revoked"))
}

#[expect(clippy::unnecessary_wraps, reason = "passed where a store may refuse")]
fn done() -> Result<v1::UpdateRefsResponse, Status> {
    Ok(v1::UpdateRefsResponse {
        operation: None,
        head_sequence: 2,
        epoch: 1,
    })
}

#[tokio::test(start_paused = true)]
async fn a_refused_resend_leaves_the_outcome_unknown() {
    let (ended, sent) = resent(denied, |_| Ok(page(2, Vec::new()))).await;
    assert!(
        matches!(cause(&ended), SyncError::Refused(refusal) if refusal.code == Code::PermissionDenied),
        "{ended:?}"
    );
    assert_eq!(sent, 2);
}

#[tokio::test(start_paused = true)]
async fn a_refused_resend_is_looked_up_in_the_log() {
    let (ended, sent) = resent(denied, nothing_then_ours).await;
    assert_eq!(ended.expect("applied").operation, Some(moved(2)));
    assert_eq!(sent, 2);
}

#[tokio::test(start_paused = true)]
async fn a_resend_that_finds_everything_done_reads_the_log_again() {
    let (ended, sent) = resent(done, nothing_then_ours).await;
    assert_eq!(ended.expect("applied").operation, Some(moved(2)));
    assert_eq!(sent, 2);
}

#[tokio::test(start_paused = true)]
async fn a_resend_that_finds_everything_done_is_success_without_a_log() {
    let (ended, sent) = resent(done, |sent| {
        if sent < 2 {
            Ok(page(1, Vec::new()))
        } else {
            Err(Status::permission_denied("no more reading"))
        }
    })
    .await;
    assert_eq!(ended.expect("applied").operation, None);
    assert_eq!(sent, 2);
}

#[tokio::test(start_paused = true)]
async fn the_last_reading_of_the_log_hides_no_restored_or_rolled_back_store() {
    let restored = v1::ListStoreOperationsResponse {
        epoch: 2,
        ..page(2, Vec::new())
    };
    for (last, name) in [(restored, "restored"), (page(0, Vec::new()), "rolled back")] {
        let (ended, sent) = resent(done, move |sent| {
            Ok(if sent < 2 {
                page(1, Vec::new())
            } else {
                last.clone()
            })
        })
        .await;
        let told = match &ended {
            Err(SyncError::StoreRestored { epoch: 2 }) => "restored",
            Err(SyncError::StoreRolledBack { .. }) => "rolled back",
            _ => "neither",
        };
        assert_eq!(told, name, "{ended:?}");
        assert_eq!(sent, 2);
    }
}

#[tokio::test(start_paused = true)]
async fn a_budget_spent_on_silence_leaves_the_outcome_unknown() {
    let script = Script {
        update_refs: Box::new(|_| Reply {
            delay: Duration::from_secs(40),
            answer: done(),
        }),
        list_store_operations: Box::new(|_| ok(page(1, Vec::new()))),
        ..Script::default()
    };
    let (_fake, repository) = open(script).await;
    let ended = repository.update_refs(&[move_main()], "", "").await;
    assert!(
        matches!(cause(&ended), SyncError::Unavailable(_)),
        "{ended:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn an_answer_that_fails_its_check_leaves_the_outcome_unknown() {
    let script = Script {
        update_refs: Box::new(|_| {
            ok(v1::UpdateRefsResponse {
                operation: Some(v1::StoreOperation {
                    repository_id: "00000000000000bb".to_owned(),
                    ..moved(2)
                }),
                head_sequence: 2,
                epoch: 1,
            })
        }),
        ..Script::default()
    };
    let (_fake, repository) = open(script).await;
    let ended = repository.update_refs(&[move_main()], "", "").await;
    assert!(matches!(cause(&ended), SyncError::Protocol(_)), "{ended:?}");
}

#[tokio::test(start_paused = true)]
async fn an_applied_update_whose_position_is_not_saved_says_so() {
    for lost in [false, true] {
        ticker();
        let memory = MemoryStore::builder()
            .token(TOKEN, reef_api::store::auth::Scope::Admin)
            .start()
            .await
            .expect("a store");
        let endpoint = memory.endpoint();
        let store = connect(&endpoint.url, &endpoint.pin).await;
        let id = store
            .create_repository("sync", "main")
            .await
            .expect("created")
            .id;
        let positions = Arc::new(Tripwire::default());
        let repository = store
            .repository(&id, Arc::clone(&positions) as Arc<dyn PositionBook>)
            .await
            .expect("opened");
        let [a] = upload(&repository, [1]).await;
        if lost {
            // GetRepository, then the UpdateRefs whose answer is lost.
            memory.lose_answer(2);
        }
        let book = Arc::clone(&positions);
        positions.at_read(2, move || book.break_saving());
        let ended = repository
            .update_refs(&[bookmark("main", None, Some(a))], "", "")
            .await;
        assert!(
            matches!(
                &ended,
                Err(SyncError::UnsavedUpdate {
                    operation: Some(_),
                    ..
                })
            ),
            "lost: {lost}, {ended:?}"
        );
    }
}

/// A call whose request is lost, against a log holding `recorded`.
async fn against(update: RefUpdate, recorded: v1::StoreOperation) -> Result<Updated, SyncError> {
    let sent = Arc::new(AtomicU64::new(0));
    let count = Arc::clone(&sent);
    let script = Script {
        update_refs: Box::new(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            fail(Status::unavailable("lost"))
        }),
        list_store_operations: Box::new(move |_| ok(page(2, vec![recorded.clone()]))),
        get_repository: Box::new(|_| ok(repository(1))),
        ..Script::default()
    };
    ticker();
    let fake = Fake::start(script).await;
    let repository = crate::positions::open_with(&fake, Arc::default()).await;
    let ended = repository.update_refs(&[update], "", "").await;
    assert_eq!(sent.load(Ordering::SeqCst), 1);
    ended
}

#[tokio::test(start_paused = true)]
async fn an_operation_of_another_kind_is_not_this_call() {
    let landed = v1::StoreOperation {
        kind: v1::StoreOperationKind::Land.into(),
        ..moved(2)
    };
    let ended = against(move_main(), landed).await;
    assert!(
        matches!(ended, Err(SyncError::RefMoved { .. })),
        "{ended:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn an_operation_that_set_another_visibility_is_not_this_call() {
    let key = RefKey::ChangeId("01".repeat(16));
    let update = RefUpdate {
        key: key.clone(),
        expected: Some(commit(1).0),
        new: Some(commit(2).0),
        visibility: v1::Visibility::Private,
    };
    let recorded = v1::StoreOperation {
        repository_id: REPOSITORY.to_owned(),
        sequence: 2,
        kind: v1::StoreOperationKind::Refs.into(),
        ref_changes: vec![v1::RefChange {
            r#ref: Some(key.wire()),
            old_commit_id: commit(1).0.hex(),
            new_commit_id: commit(2).0.hex(),
            visibility: v1::Visibility::Shared.into(),
        }],
        ..v1::StoreOperation::default()
    };
    let ended = against(update, recorded).await;
    assert!(
        matches!(ended, Err(SyncError::RefMoved { .. })),
        "{ended:?}"
    );
}
